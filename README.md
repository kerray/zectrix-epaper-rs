# zectrix-epaper-rs

Rust `no_std` firmware and drivers for two ZECTRIX e-paper devkits built on the ESP32-S3:

| App | Device | Panel | What it does |
| --- | --- | --- | --- |
| [`apps/note4c`](apps/note4c) | NOTE4C Devkit | 4.2" 400×300, black/white/yellow/red | **frame client**: wakes, fetches a server-rendered frame over HTTPS, shows it, deep-sleeps until the server's `X-Next-Refresh`. Optional: [questions by voice](docs/VOICE_ONLY.md), answered from the speaker (not yet tried on a device) |
| [`apps/note4`](apps/note4) | NOTE4 Developer Kit | 4.2" 400×300, black/white | **interactive screens** with partial refresh (~0.8 s per change): on-device menu, server-rendered screens with rows to press, a home screen refreshed on a timer, and [push-to-talk](#push-to-talk-note4); deep sleep after 60 s, wake on OK |
| [`apps/audio`](apps/audio) | either | not used | **audio loopback** (voice V1): hold OK to record from the mic, release to hear it back; beeps; see [AUDIO.md](docs/AUDIO.md) |

Both boards are the same V1.0 hardware: ESP32-S3 N16R8 and a Solomon **SSD2683** panel
controller. Only the panel differs. The devices stay thin: rendering happens on a server you
run, following the small [frame protocol](docs/FRAME_PROTOCOL.md).

**Status:** an earlier build of this client has run on a NOTE4C since early October 2026;
the current `.env`-configurable build has not been flashed yet. The NOTE4 build with
server screens and push-to-talk runs on a NOTE4 (since 2026-12-29). There is no example
server for the NOTE4 screens yet, only the protocol. Next steps: [ROADMAP](docs/ROADMAP.md).

Not affiliated with ZECTRIX. "ZECTRIX", "NOTE4" and "NOTE4C" name the hardware this runs on.

## Layout

```
crates/ssd2683        SSD2683 driver: 4-colour + mono full refresh, mono partial refresh, embedded-graphics frames (host-tested)
crates/es8311         ES8311 audio codec driver over embedded-hal I2C (host-tested)
crates/zectrix-board  pin map, battery maths, beeps (host-tested); `hal` feature: power latch, audio power, ADC, deep sleep
crates/zectrix-net    Wi-Fi station, HTTPS GET (mbedtls-rs), HTTP/1.x head + URL parser, dotenv reader (host-tested)
crates/zectrix-screen NOTE4 interactive screens: menus, drawing, partial-refresh presenter, bundle/patch parser, refresh policy, buttons, session (host-tested)
crates/zectrix-voice  push-to-talk logic: recording, base64 upload body, time limits, what follows a failure, playing a spoken answer (host-tested); `hal` feature: the audio thread and the upload
apps/note4c           NOTE4C frame client
apps/note4            NOTE4 on-device menu with partial refresh, server screens, push-to-talk
apps/audio            mic → PSRAM → speaker loopback (both devices, panel untouched)
partitions/           factory 16 MB partition tables of the NOTE4C and the NOTE4 devkit
docs/                 hardware, flashing, frame protocol, roadmap, research notes
tools/                reference-repo list, vendor file list (URLs + SHA-256), fetch scripts, screen-bundle.py
```

## Push-to-talk (NOTE4)

Hold OK, on any screen or to wake the device, speak after the beep, and release. The answer
comes back as a screen.

- **The device** records up to 30 s from its microphone while Wi-Fi joins, then sends the
  recording in one HTTPS `POST` and shows the screen it gets back.
- **Your server** does the rest: speech to text, whatever answers the question or acts on
  it, and drawing the answer. This repo has no server for it; the request and the answer
  format are in [docs/INTERACTIVE.md](docs/INTERACTIVE.md#voice-request).
- **What the server may do is up to you.** Anyone who can hold the button can ask, so give
  it a short, fixed list of actions. A question is never sent twice.
- **Speed:** in our tests Wi-Fi joined 1–3 s after waking from sleep, and a server with
  local speech recognition answered in 9–12 s.

It is part of `apps/note4` as soon as `SCREEN_URL` is set (see below).

## Quick start

Needs rustup with the stable toolchain, [just](https://github.com/casey/just) and a C
compiler (`build-essential`). `just setup` installs espup 0.17.1, espflash 4.6.0 and the
Xtensa Rust toolchain `1.97.0.0` (the version CI uses).

```sh
just setup                  # espup (Xtensa Rust) + espflash, once
. ~/export-esp.sh
just test                   # host tests
cp .env.example .env        # then edit it, see "Configuration"
just build note4c           # or: just check   (everything CI runs)

# with a device on USB — read docs/FLASHING.md first
just backup note4c          # two full 16 MiB backups, compared
just partitions backups/note4c-<stamp>-a.bin
just flash note4c           # writes only ota_0 (0x20000) + blanks otadata; keeps the bootloader
just monitor note4c         # or: just monitor note4
```

Flash and test on USB power: an image that crashes before it latches power switches a
battery-powered unit off.

`cargo run` is disabled on purpose. `espflash flash` would replace the factory bootloader.
`just flash` refuses unless a file `backups/<app>-*-a.bin` exists (it does not check what is
in it, so take it with `just backup`) and the device's partition table is the one known for
that app, so a NOTE4 image cannot land on a NOTE4C or the other way round.

## Configuration

The apps compile their settings in (there is no provisioning mode yet). `build.rs` takes
each value from the environment or, failing that, from a dotenv file: `$ZECTRIX_ENV` if set,
otherwise the nearest `.env` from the app's directory up to the workspace root (or the first
directory with `.git`). Values are not printed at the default verbosity, but `cargo -vv`
shows them and `target/` contains them. Values with control characters (CR, LF, …), an
SSID over 32 bytes, a password outside 8–64 bytes, or a URL and key too long for the
768-byte request fail the build with a message.

| Variable | Required | Meaning |
| --- | --- | --- |
| `WIFI_SSID`, `WIFI_PASSWORD` | yes | WPA2 / WPA2-WPA3 network |
| `FRAME_URL` | NOTE4C | `https://host[:port]/path?query` of your frame server |
| `FRAME_KEY` | no | sent as `Authorization: Bearer …`; omitted when empty (old name `NOTE4_FRAME_KEY` still accepted) |
| `FRAME_CA_PEM` | no | PEM file with the trust anchor for the server; relative to the `.env` file. Default: ISRG Root X1 (Let's Encrypt) |
| `VOICE_URL` | no | NOTE4C: where spoken questions go; must have `reply=audio` in its query ([VOICE_ONLY.md](docs/VOICE_ONLY.md)). Without it: no voice |
| `VOICE_KEY` | no | NOTE4C: bearer token for `VOICE_URL`. `FRAME_KEY` is not sent there. The trust anchor is `FRAME_CA_PEM` |
| `ZECTRIX_ENV` | no | path of the dotenv file (useful when this repo is a submodule); a relative path is relative to the app's directory |

`apps/note4c` needs the Wi-Fi settings and `FRAME_URL`. `apps/note4` also builds without any
of them, as an offline menu; for server screens and push-to-talk set the Wi-Fi settings and:

| Variable | Required | Meaning |
| --- | --- | --- |
| `SCREEN_URL` | yes | `https://host[:port]/path?query` of your screen server; the firmware appends `screen=<id>` |
| `SCREEN_KEY` | no | sent as `Authorization: Bearer …` |
| `VOICE_URL` | no | where questions go, on the same host and port. Default: `SCREEN_URL` with its last path segment replaced by `voice`. One with `reply=audio` is the NOTE4C's and is ignored |
| `SCREEN_CA_PEM` | no | like `FRAME_CA_PEM` |

Dotenv syntax: `KEY=value` or `export KEY=value`; `#` comment lines; one pair of matching
quotes is stripped; in unquoted values ` #` starts a comment; the last duplicate wins
(details in `crates/zectrix-net/src/dotenv.rs`).

The built image contains these values, so treat `target/` like the `.env` itself. Flash
backups contain them too (and the factory firmware's own Wi-Fi settings); `backups/` is
git-ignored.

## Working with an AI coding agent

The repo was developed with [Claude Code](https://claude.com/claude-code) and is set up for
coding agents: [CLAUDE.md](CLAUDE.md) (also reached through [AGENTS.md](AGENTS.md)) gives an
agent the build facts, the hardware and flashing rules, and how to add your own app or
frame server. Point your agent at it before it touches a device.

## Using this repo from another one

Keep personal configuration and server code in your own (private) repo and add this one as
a git submodule, e.g. at `upstream/`:

- `.env` in your repo, plus `.cargo/config.toml` with
  `[env] ZECTRIX_ENV = { value = ".env", relative = true }` so builds find it;
- `import 'upstream/justfile'` in your justfile reuses all recipes (`build`, `flash`, …);
  backups land in your repo's `backups/`;
- your own apps can depend on `upstream/crates/*` by path.

## Documentation

- [docs/HARDWARE.md](docs/HARDWARE.md): pin map, controller command sequences, flash layout
- [docs/FLASHING.md](docs/FLASHING.md): backup, flashing and restore
- [docs/FRAME_PROTOCOL.md](docs/FRAME_PROTOCOL.md): what the frame server must answer
- [docs/ROADMAP.md](docs/ROADMAP.md): goals, architecture, milestones, open questions
- [docs/INTERACTIVE.md](docs/INTERACTIVE.md): NOTE4 screens, buttons, push-to-talk and their server protocol
- [docs/VOICE_ONLY.md](docs/VOICE_ONLY.md): NOTE4C questions by voice, answered from the speaker
- [docs/RUST_RESEARCH.md](docs/RUST_RESEARCH.md): Rust stack choice (esp-hal 1.2 no_std vs esp-idf std), versions
- [docs/EMINI_HOME_ANALYSIS.md](docs/EMINI_HOME_ANALYSIS.md): what fiedoruk/emini-home (C, NOTE4C) does and what we reuse
- [docs/vendor/RESEARCH_NOTES.md](docs/vendor/RESEARCH_NOTES.md): full vendor research with sources.
  The vendor files themselves (wiki, schematic, datasheets, firmware images) are not
  redistributed; `just fetch-vendor` downloads them and checks their hashes.

## Licence and credits

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your
option. Unless you state otherwise, any contribution you submit for inclusion is dual
licensed as above, without additional terms.

The panel sequences and pin map are ported from MIT-licensed work by Zectrix Lab, LazyYoun
(macheng2017) and Tomasz Fiedoruk (emini-home); the battery curve comes from xiaozhi-esp32
(Shenzhen Xinzhi Future Technology Co., Ltd. and Project Contributors, MIT). The build-script
linker helpers are from the esp-generate template (esp-rs, MIT / Apache-2.0). See
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

//! NOTE4 (black/white) firmware: a home screen from the server and an on-device menu
//! driven by the three buttons.
//!
//! * **Home:** after a reset the device fetches the `home` screen (the weather board with
//!   the next events, rendered by the server) and shows it; OK opens the menu, and the
//!   menu's Home row or Up held on the root menu goes back. Before sleeping, home is
//!   drawn again with a full refresh, so it stays on the panel; the device then wakes on
//!   the server's `X-Next-Refresh` (clamped to 5 min .. 12 h) to refresh it without
//!   starting the menu. OK wakes it straight into the menu.
//! * The menu ([`zectrix_screen::menu`]): Up/Down move, OK opens
//!   a submenu or runs the item, every submenu has a Back row on top, Up held goes back.
//! * Each change is one partial refresh of whatever changed ([`zectrix_screen::Presenter`];
//!   ~0.8 s on the NOTE4), with a full refresh after 16 partials. Up/Down act on press.
//! * Presses made during a refresh are logged ([`input`]) and applied together afterwards,
//!   then shown with one refresh: three quick Downs cost two refreshes, not three.
//! * After 60 s without a press the device goes to deep sleep, showing home (or, without a
//!   server or a home screen, a sleep screen); OK wakes it.
//! * OK held (> 0.4 s) on any screen, or while it wakes the device: push-to-talk. The
//!   question is recorded ([`voice`]), sent to the server, and the answer's screen shown.
//! * Down held 3 s switches it off (the power latch is released; on USB power it sleeps
//!   instead).
//!
//! Lights, Calendar, Weather and Last answer come from the server
//! (docs/INTERACTIVE.md, "Protocol"). System holds local screens: device
//! info, a button test and the partial-refresh lab ([`lab`]).

#![no_std]
#![no_main]
// From the esp-generate 1.4.0 template (Copyright (c) 2024 esp-rs, MIT OR Apache-2.0).
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use core::fmt::Write as _;

mod crash;
mod input;
mod lab;
#[cfg(screen_server)]
mod remote;
#[cfg(screen_server)]
mod voice;

/// Without a server there is nobody to ask, so OK held does nothing.
#[cfg(not(screen_server))]
mod voice {
    pub fn active() -> bool {
        false
    }

    pub fn disarm() -> bool {
        true
    }

    pub fn arm() {}

    pub async fn shut_down() {}
}

use embassy_executor::Spawner;
use embassy_time::Timer;
use embedded_graphics::{
    mono_font::{MonoTextStyle, ascii::FONT_10X20},
    pixelcolor::BinaryColor,
    prelude::{Point, Size},
    primitives::Rectangle,
};
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    psram::{Psram, PsramConfig, PsramMode},
    rtc_cntl::WakeupSource,
    spi::{
        Mode as SpiMode,
        master::{Config as SpiConfig, Spi},
    },
    time::{Duration, Instant, Rate},
    timer::timg::TimerGroup,
};
use input::{ButtonDelay, Sampler, now_ms};
use log::{error, info, warn};
use ssd2683::{MonoFrame, Panel, Ssd2683, Timing};
use static_cell::{ConstStaticCell, StaticCell};
#[cfg(screen_server)]
use tinyrlibc as _;
use zectrix_board::power::{self, Battery, PowerLatch};
#[cfg(screen_server)]
use zectrix_net::report::Wake;
use zectrix_screen::{
    ButtonConfig, Event, Layout, Merge, Presenter, RefreshPolicy, Screen, Session, Shown, Update,
    menu::{Item, Menu, Nav, Outcome},
    view::{self, Label, Theme},
};

esp_bootloader_esp_idf::esp_app_desc!();

/// 15 000 bytes, kept out of the stack.
static FRAME: ConstStaticCell<MonoFrame> = ConstStaticCell::new(MonoFrame::new());
/// What is on the panel now, for partial refreshes (another 15 000 bytes).
static SHADOW: ConstStaticCell<MonoFrame> = ConstStaticCell::new(MonoFrame::new());
/// The buttons, shared by the main loop and the panel driver's delay.
static SAMPLER: StaticCell<Sampler> = StaticCell::new();
/// The last screen bundle from the server (a 10-row list is about 35 KB), in PSRAM.
const BUNDLE_MAX: usize = 40 * 1024;
/// The home screen, kept apart from [`BUNDLE`] so opening a list does not lose it
/// (a frame-only bundle is 15 008 bytes).
static HOME_BUF: ConstStaticCell<[u8; HOME_MAX]> = ConstStaticCell::new([0; HOME_MAX]);
const HOME_MAX: usize = 15 * 1024;
/// TCP send buffer for spoken questions, in PSRAM. The 1 KiB of the other requests would
/// allow one segment per round trip: a minute for a long question.
#[cfg(screen_server)]
const UPLOAD_TX: usize = 32 * 1024;
/// The answer to a spoken question. Its id is what is fetched when the answer itself was
/// lost.
#[cfg(screen_server)]
const VOICE: Source = Source {
    id: "answer",
    title: "Voice question",
};
/// Say that Wi-Fi is not up yet once a question has waited this long for it.
#[cfg(screen_server)]
const WIFI_PATIENCE_MS: u64 = 3_000;
/// An OK that woke the device and is still down: how long after the start to wait for it
/// to become a question (0.4 s) or a short press, before the menu is drawn.
#[cfg(screen_server)]
const WAKE_HOLD_MS: u64 = 700;
/// The default screen.
const HOME: Source = Source {
    id: "home",
    title: "ZECTRIX NOTE4",
};
/// Home older than this is fetched again before sleep.
const HOME_STALE_MS: u64 = 5 * 60 * 1000;
/// Timed wakes to refresh home: the server's `X-Next-Refresh`, else these.
const DEFAULT_SLEEP_S: u32 = 30 * 60;
const RETRY_SLEEP_S: u32 = 15 * 60;
const MIN_SLEEP_S: u32 = 5 * 60;
const MAX_SLEEP_S: u32 = 12 * 3600;

/// A server screen id, for pressing its rows.
type ScreenId = heapless::String<24>;

/// A fetched bundle's length, `X-Next-Refresh` and `X-Screen`, or why it failed.
type FetchResult = Result<(usize, Option<u32>, Option<ScreenId>), Label>;

/// Partial refreshes before a full one. Ghosting was hard to see after many more.
const MAX_PARTIALS: u16 = 16;
const BUTTON_POLL_MS: u32 = 10;

/// What a menu item does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// Back to the home screen (fetched if there is none yet).
    Home,
    Open(View),
    /// Fetch a screen from the server.
    Fetch(Source),
    Lab,
    FullRefresh,
    Sleep,
}

/// A server screen: its id in `screen=<id>` and a title for the loading and error screens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Source {
    id: &'static str,
    title: &'static str,
}

/// A screen other than the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Info,
    Network,
    ButtonTest,
    /// The home screen in [`Ui::home`].
    Home,
    /// The bundle in [`Ui::bundle`].
    Server(Source),
    Loading(Source),
    /// A spoken question is on its way.
    #[cfg(screen_server)]
    Asking(Asking),
    /// Loading failed; [`Ui::error`] says why.
    Failed(Source),
    Asleep,
    Off,
    /// The previous run panicked; [`Ui::crash`] has the message.
    Crashed,
}

/// What a spoken question is waiting for.
#[cfg(screen_server)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asking {
    Wifi,
    Answer,
    /// The answer was lost ([`Ui::error`] says how); the last answer is fetched instead.
    Lost,
}

const fn fetch(id: &'static str, title: &'static str) -> Action {
    Action::Fetch(Source { id, title })
}

static SYSTEM: Menu<Action> = Menu::new(
    "System",
    &[
        Item::action("Device info", Action::Open(View::Info)),
        Item::action("Network", Action::Open(View::Network)),
        Item::action("Button test", Action::Open(View::ButtonTest)),
        Item::action("Refresh lab", Action::Lab),
        Item::action("Full refresh", Action::FullRefresh),
        Item::action("Sleep now", Action::Sleep),
    ],
);

static ROOT: Menu<Action> = Menu::new(
    "ZECTRIX NOTE4",
    &[
        Item::action("Home", Action::Home),
        Item::action("Lights", fetch("lights", "Lights")),
        Item::action("Calendar", fetch("calendar", "Calendar")),
        Item::action("Weather", fetch("weather", "Weather")),
        Item::action("Last answer", fetch("answer", "Last answer")),
        Item::action("Server demo", fetch("demo", "Server demo")),
        Item::submenu("System", &SYSTEM),
    ],
);

/// Readings shown on the info screen.
struct Status {
    battery_mv: Option<u32>,
    charging: bool,
    full: bool,
    woke_by_ok: bool,
}

struct Ui {
    nav: Nav<Action>,
    /// `None` while the menu is shown.
    view: Option<View>,
    theme: Theme<MonoTextStyle<'static, BinaryColor>>,
    presenter: Presenter,
    /// Button test: the last event and the raw levels (up, down, ok; true = pressed).
    last_event: Option<Event>,
    levels: [bool; 3],
    /// The server screen: bundle bytes, length and selected row.
    /// Empty without PSRAM.
    bundle: &'static mut [u8],
    bundle_len: usize,
    bundle_sel: Option<usize>,
    /// The shown server screen's id when OK on a row does something (`X-Screen`).
    pressable: Option<ScreenId>,
    /// A press is on the way to the server: its row is marked.
    pressing: bool,
    /// The home screen: bundle bytes and length (0 = none yet), when it was fetched and
    /// the server's `X-Next-Refresh` with it.
    home: &'static mut [u8; HOME_MAX],
    home_len: usize,
    home_at_ms: u64,
    next_refresh_s: Option<u32>,
    /// Why the last server screen failed.
    error: Label,
    /// Second line of a failed fetch: phase, bytes, Wi-Fi state (remote::Net::detail).
    error_detail: Label,
    /// The previous run's panic message, shown once at boot.
    crash: Option<heapless::String<120>>,
    /// The Network screen's lines, kept up to date by the main loop.
    net_lines: [Label; 4],
}

impl Ui {
    fn draw(&mut self, frame: &mut MonoFrame, status: &Status) {
        if let Some(View::Home) = self.view
            && let Ok(screen) = Screen::new(&mut self.home[..self.home_len])
        {
            screen.compose(frame);
            return;
        }
        if let Some(View::Server(_)) = self.view
            && let Ok(mut screen) = Screen::new(&mut self.bundle[..self.bundle_len])
        {
            if let Some(sel) = self.bundle_sel {
                screen.select(sel, frame, Merge::Always);
            }
            screen.compose(frame);
            if self.pressing
                && let Some(r) = self.bundle_sel.and_then(|i| screen.layout().row_rect(i))
            {
                let rect = Rectangle::new(
                    Point::new(r.x.into(), r.y.into()),
                    Size::new(r.w.into(), r.h.into()),
                );
                let _ = view::draw_row_mark(frame, &self.theme, rect, "...");
            }
            return;
        }
        let t = &self.theme;
        let Some(view) = self.view else {
            let partials = self.presenter.policy().partials();
            let _ = view::draw_menu(frame, t, &self.nav, |a, out| match a {
                Action::FullRefresh => write!(out, "{partials}/{MAX_PARTIALS}"),
                Action::Fetch(_) if !cfg!(screen_server) => out.write_str("n/a"),
                _ => Ok(()),
            });
            return;
        };
        let mut lines: [Label; 6] = Default::default();
        let title = match view {
            View::Info => {
                let _ = write!(lines[0], "Firmware {}", env!("CARGO_PKG_VERSION"));
                match status.battery_mv {
                    Some(mv) => {
                        let _ = write!(
                            lines[1],
                            "Battery {mv} mV, ~{}%",
                            zectrix_board::battery::percent(mv)
                        );
                    }
                    None if cfg!(screen_server) => {
                        let _ = lines[1].push_str("Battery: read after Wi-Fi");
                    }
                    None => {
                        let _ = lines[1].push_str("Battery: no reading");
                    }
                }
                let _ = lines[2].push_str(if status.charging {
                    "Charging"
                } else if status.full {
                    "Charged"
                } else {
                    "On battery or USB"
                });
                let up_s = Instant::now().duration_since_epoch().as_secs();
                let _ = write!(lines[3], "Awake {} min {} s", up_s / 60, up_s % 60);
                let _ = lines[4].push_str(if status.woke_by_ok {
                    "Woken by OK"
                } else {
                    "Started by reset"
                });
                let _ = write!(
                    lines[5],
                    "Partials since full: {}",
                    self.presenter.policy().partials()
                );
                "Device info"
            }
            View::ButtonTest => {
                let [u, d, o] = self.levels.map(|p| if p { "down" } else { "up" });
                let _ = write!(lines[0], "Up {u}  Down {d}  OK {o}");
                let _ = match self.last_event {
                    Some(e) => write!(lines[1], "Last: {e:?}"),
                    None => lines[1].write_str("Last: -"),
                };
                let _ = lines[3].push_str("Hold Up 1 s to go back.");
                let _ = lines[4].push_str("Hold OK: talk, Down 3 s: off.");
                "Button test"
            }
            View::Loading(src) => {
                let _ = lines[0].push_str("Loading...");
                let _ = lines[1].push_str("Wi-Fi and server,");
                let _ = lines[2].push_str("a few seconds the first time.");
                src.title
            }
            #[cfg(screen_server)]
            View::Asking(step) => {
                let text = match step {
                    Asking::Wifi => ["Question recorded.", "Waiting for Wi-Fi...", ""],
                    Asking::Answer => [
                        "Question sent.",
                        "Waiting for the answer,",
                        "usually 10 to 20 seconds.",
                    ],
                    Asking::Lost => [
                        &self.error,
                        "The question is not sent again.",
                        "Loading the last answer...",
                    ],
                };
                for (line, text) in lines.iter_mut().zip(text) {
                    let _ = line.push_str(text);
                }
                VOICE.title
            }
            View::Failed(src) | View::Server(src) => {
                #[cfg(screen_server)]
                let voice = src == VOICE;
                #[cfg(not(screen_server))]
                let voice = false;
                let _ = lines[0].push_str(if voice {
                    "No answer:"
                } else {
                    "Could not load:"
                });
                let _ = lines[1].push_str(&self.error);
                let _ = lines[2].push_str(&self.error_detail);
                let _ = write!(lines[3], "free heap {} KB", esp_alloc::HEAP.free() / 1024);
                let _ = lines[4].push_str("OK: back");
                src.title
            }
            View::Network => {
                for (dst, src) in lines.iter_mut().zip(&self.net_lines) {
                    let _ = dst.push_str(src);
                }
                "Network"
            }
            View::Crashed => {
                let _ = lines[0].push_str("The last run crashed:");
                if let Some(msg) = &self.crash {
                    // 38 characters fit a row of the 10x20 font.
                    let mut rest = msg.as_str();
                    for line in lines.iter_mut().skip(1).take(4) {
                        let cut = rest.char_indices().nth(38).map_or(rest.len(), |(i, _)| i);
                        let _ = line.push_str(&rest[..cut]);
                        rest = &rest[cut..];
                    }
                }
                let _ = lines[5].push_str("OK: menu");
                "ZECTRIX NOTE4"
            }
            // Only when the home bundle does not parse (drawn above otherwise).
            View::Home => {
                let _ = lines[0].push_str("No home screen.");
                let _ = lines[1].push_str("OK opens the menu.");
                "ZECTRIX NOTE4"
            }
            View::Asleep => {
                let _ = lines[0].push_str("Asleep.");
                let _ = lines[1].push_str("OK opens the menu.");
                if let Some(mv) = status.battery_mv {
                    let _ = write!(
                        lines[3],
                        "Battery ~{}%",
                        zectrix_board::battery::percent(mv)
                    );
                }
                "ZECTRIX NOTE4"
            }
            View::Off => {
                let _ = lines[0].push_str("Switched off.");
                let _ = lines[1].push_str("The power key (Down)");
                let _ = lines[2].push_str("switches it on.");
                "ZECTRIX NOTE4"
            }
        };
        let back = matches!(
            view,
            View::Info | View::Network | View::ButtonTest | View::Failed(_) | View::Crashed
        );
        let _ = view::draw_title(frame, t, title, back.then_some("OK: back"));
        let _ = view::draw_lines(frame, t, lines.iter().map(|l| l.as_str()));
    }
}

/// What the main loop does after an event.
enum Effect {
    None,
    Redraw(Update),
    Fetch(Source),
    /// Press this row of the shown server screen.
    Press(Source, usize),
    Lab,
    FullRefresh,
    Sleep,
    Off,
}

impl Ui {
    fn handle(&mut self, event: Event) -> Effect {
        if event == Event::Off {
            return Effect::Off;
        }
        // Home: OK opens the menu (at its root), nothing else does anything.
        if let Some(View::Home) = self.view {
            return match event {
                Event::Select => {
                    self.view = None;
                    self.nav = Nav::new(&ROOT, self.theme.rows_per_page());
                    Effect::Redraw(Update::NewScreen)
                }
                _ => Effect::None,
            };
        }
        // Up held on the root menu goes home.
        if self.view.is_none() && event == Event::Back && self.nav.depth() == 1 {
            return self.go_home();
        }
        if let Some(View::Server(src)) = self.view {
            return match event {
                Event::Up | Event::Down => {
                    self.move_server(event == Event::Down);
                    Effect::Redraw(Update::Change)
                }
                // Rows the server acts on: OK presses the row, Up held goes back.
                Event::Select if self.pressable.is_some() && self.bundle_sel.is_some() => {
                    Effect::Press(src, self.bundle_sel.unwrap_or_default())
                }
                // Otherwise OK goes back, like on the local screens.
                Event::Select | Event::Back => {
                    self.view = None;
                    Effect::Redraw(Update::NewScreen)
                }
                _ => Effect::None,
            };
        }
        if let Some(View::Loading(_)) = self.view {
            return Effect::None;
        }
        #[cfg(screen_server)]
        if let Some(View::Asking(_)) = self.view {
            return Effect::None;
        }
        if let Some(view) = self.view {
            if view == View::ButtonTest {
                self.last_event = Some(event);
                if event != Event::Back {
                    return Effect::Redraw(Update::Change);
                }
            }
            return match event {
                Event::Select | Event::Back => {
                    self.view = None;
                    Effect::Redraw(Update::NewScreen)
                }
                // Info: Up/Down re-read the values.
                Event::Up | Event::Down if matches!(view, View::Info | View::Network) => {
                    Effect::Redraw(Update::Change)
                }
                _ => Effect::None,
            };
        }
        match self.nav.handle(event) {
            Outcome::Activate(Action::Home) => self.go_home(),
            Outcome::Activate(Action::Open(view)) => {
                self.view = Some(view);
                Effect::Redraw(Update::NewScreen)
            }
            Outcome::Activate(Action::Fetch(src)) => Effect::Fetch(src),
            Outcome::Activate(Action::Lab) => Effect::Lab,
            Outcome::Activate(Action::FullRefresh) => Effect::FullRefresh,
            Outcome::Activate(Action::Sleep) => Effect::Sleep,
            o if o.page_changed() => Effect::Redraw(Update::NewScreen),
            o if o.redraw() => Effect::Redraw(Update::Change),
            // The recorder handles Talk (OK held) itself; Back on the root does nothing.
            _ => Effect::None,
        }
    }
}

impl Ui {
    /// Move the server screen's selection one selectable row, wrapping around.
    fn move_server(&mut self, down: bool) {
        let Ok(layout) = Layout::parse(&self.bundle[..self.bundle_len]) else {
            return;
        };
        let rows = layout.selectable();
        if rows.is_empty() {
            return;
        }
        let cur = self.bundle_sel.unwrap_or(rows.start);
        self.bundle_sel = Some(if down {
            if cur + 1 >= rows.end {
                rows.start
            } else {
                cur + 1
            }
        } else if cur <= rows.start {
            rows.end - 1
        } else {
            cur - 1
        });
    }

    /// The result of a fetch: show the bundle, or why it failed.
    /// Show home, or fetch it when there is none yet.
    fn go_home(&mut self) -> Effect {
        if self.home_len == 0 {
            return Effect::Fetch(HOME);
        }
        self.view = Some(View::Home);
        Effect::Redraw(Update::NewScreen)
    }

    /// The result of a home fetch (into [`Ui::bundle`], the scratch buffer): on success
    /// copy it to [`Ui::home`] and show it. On failure the last good home is kept.
    fn home_loaded(&mut self, result: FetchResult) -> bool {
        let checked = result.and_then(|(len, next, _)| {
            if len > self.home.len() {
                let mut why = Label::new();
                let _ = write!(why, "home too large: {len} B");
                return Err(why);
            }
            match Layout::parse(&self.bundle[..len]) {
                Ok(_) => Ok((len, next)),
                Err(e) => {
                    let mut why = Label::new();
                    let _ = write!(why, "bad screen: {e:?}");
                    Err(why)
                }
            }
        });
        // The scratch buffer no longer holds a list screen.
        self.bundle_len = 0;
        match checked {
            Ok((len, next)) => {
                self.home[..len].copy_from_slice(&self.bundle[..len]);
                self.home_len = len;
                self.home_at_ms = now_ms();
                self.next_refresh_s = next;
                self.view = Some(View::Home);
                true
            }
            Err(why) => {
                self.error = why;
                self.view = Some(View::Failed(HOME));
                false
            }
        }
    }

    fn loaded(&mut self, src: Source, result: FetchResult) {
        if src == HOME {
            self.home_loaded(result);
            return;
        }
        if let Ok((0, _, _)) = result {
            self.bundle_len = 0;
            self.pressable = None;
            self.view = None;
            return;
        }
        match result.and_then(
            |(len, _, screen)| match Layout::parse(&self.bundle[..len]) {
                Ok(layout) => Ok((len, screen, layout)),
                Err(e) => {
                    let mut why = Label::new();
                    let _ = write!(why, "bad screen: {e:?}");
                    Err(why)
                }
            },
        ) {
            Ok((len, screen, layout)) => {
                self.bundle_len = len;
                self.pressable = screen;
                self.bundle_sel =
                    (!layout.selectable().is_empty()).then(|| layout.initial_selected());
                self.view = Some(View::Server(src));
            }
            Err(why) => {
                self.error = why;
                self.view = Some(View::Failed(src));
            }
        }
    }
}

/// The background Wi-Fi start.
#[cfg(screen_server)]
enum NetState {
    Starting,
    Up(remote::Net),
    Failed(Label),
}

#[cfg(screen_server)]
impl From<Result<remote::Net, Label>> for NetState {
    fn from(r: Result<remote::Net, Label>) -> Self {
        match r {
            Ok(net) => NetState::Up(net),
            Err(why) => {
                warn!("network: {why}");
                NetState::Failed(why)
            }
        }
    }
}

/// The Network screen: state, link and the last fetch's timings.
#[cfg(screen_server)]
fn net_lines(net: &NetState, up_ms: u64) -> [Label; 4] {
    let mut l: [Label; 4] = Default::default();
    match net {
        NetState::Starting => {
            let _ = l[0].push_str("Wi-Fi: starting...");
        }
        NetState::Up(n) => {
            let _ = write!(
                l[0],
                "Wi-Fi up {}.{} s after boot",
                up_ms / 1000,
                up_ms % 1000 / 100
            );
            let _ = l[1].push_str(&n.link);
            let _ = l[2].push_str("Last fetch:");
            let _ = l[3].push_str(if n.last_fetch.is_empty() {
                "-"
            } else {
                &n.last_fetch
            });
        }
        NetState::Failed(why) => {
            let _ = l[0].push_str("Wi-Fi failed:");
            let _ = l[1].push_str(why);
        }
    }
    l
}

#[cfg(screen_server)]
fn label(text: &str) -> Label {
    let mut l = Label::new();
    let _ = l.push_str(text);
    l
}

/// The battery ADC, set up on the first read.
enum BatteryAdc {
    Idle(
        esp_hal::peripherals::ADC1<'static>,
        esp_hal::peripherals::GPIO4<'static>,
    ),
    Ready(Battery<'static>),
    Taken,
}

impl BatteryAdc {
    /// Read the battery and keep the result for the `X-Battery-mV` of later fetches.
    fn read_mv(&mut self) -> Option<u32> {
        let mv = self.sample();
        #[cfg(screen_server)]
        remote::store_battery(mv);
        mv
    }

    fn sample(&mut self) -> Option<u32> {
        if let BatteryAdc::Idle(..) = self
            && let BatteryAdc::Idle(adc, pin) = core::mem::replace(self, BatteryAdc::Taken)
        {
            *self = BatteryAdc::Ready(Battery::new(adc, pin));
        }
        match self {
            BatteryAdc::Ready(b) => b.read_mv(),
            _ => None,
        }
    }
}

/// The buffers in the 8 MB PSRAM. It is not added to the heap: Wi-Fi, TLS and atomics must
/// stay in internal RAM. All empty if the PSRAM does not answer.
struct Buffers {
    bundle: &'static mut [u8],
    #[cfg(screen_server)]
    upload_tx: &'static mut [u8],
    #[cfg(screen_server)]
    recording: &'static mut [u32],
}

impl Buffers {
    fn new(psram: esp_hal::peripherals::PSRAM<'static>) -> Self {
        let psram = Psram::new(
            psram,
            PsramConfig {
                mode: PsramMode::OctalSpi,
                ..PsramConfig::default()
            },
        );
        let (base, size) = psram.raw_parts();
        #[cfg(screen_server)]
        let (tx, frames) = (UPLOAD_TX, zectrix_voice::MAX_FRAMES);
        #[cfg(not(screen_server))]
        let (tx, frames) = (0, 0);
        let fits = size >= BUNDLE_MAX + tx + frames * size_of::<u32>();
        info!("PSRAM {} KiB", size / 1024);
        if !fits {
            error!("not enough PSRAM: no server screens and no voice");
            return Self {
                bundle: &mut [],
                #[cfg(screen_server)]
                upload_tx: &mut [],
                #[cfg(screen_server)]
                recording: &mut [],
            };
        }
        // SAFETY: mapped RAM that nothing else uses, handed out once (PSRAM is a singleton)
        // in three parts that do not overlap; both sizes in front of the frames are
        // multiples of 4. Any contents are valid for these types.
        unsafe {
            Self {
                bundle: core::slice::from_raw_parts_mut(base, BUNDLE_MAX),
                #[cfg(screen_server)]
                upload_tx: core::slice::from_raw_parts_mut(base.add(BUNDLE_MAX), tx),
                #[cfg(screen_server)]
                recording: core::slice::from_raw_parts_mut(
                    base.add(BUNDLE_MAX + tx).cast(),
                    frames,
                ),
            }
        }
    }
}

/// Draw the current screen and show it with as small a refresh as the policy allows.
fn show(
    ui: &mut Ui,
    epd: &mut lab::Epd,
    frame: &mut MonoFrame,
    shadow: &mut MonoFrame,
    status: &Status,
    update: Update,
) {
    ui.draw(frame, status);
    let t = Instant::now();
    match ui.presenter.show(epd, frame, shadow, update) {
        Ok(Shown::Unchanged) => {}
        Ok(shown) => info!("{shown:?} in {} ms", t.elapsed().as_millis()),
        Err(e) => error!("display: {e:?}"),
    }
}

/// Whether this timed wake runs the idle recorder thread: every other one does, though it
/// never records then. Nobody is watching and nothing else differs, so `X-Net` (`wT1` against
/// `wT0`) shows whether the thread alone slows the join. Remove once that is settled.
#[cfg(screen_server)]
fn recorder_test() -> bool {
    // Arbitrary after power-up, which is fine: only the lowest bit counts.
    #[esp_hal::ram(unstable(rtc_fast, persistent))]
    static mut S_TIMED_WAKES: u32 = 0;
    // SAFETY: called once per boot, by the main task.
    unsafe {
        S_TIMED_WAKES = S_TIMED_WAKES.wrapping_add(1);
        S_TIMED_WAKES % 2 == 1
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // First: keep ourselves powered on battery.
    let latch = PowerLatch::engage(p.GPIO17);

    esp_println::logger::init_logger_from_env();
    // Wi-Fi and mbedtls allocate; the bootloader's RAM is free after boot.
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    // 8 KiB of it are the recorder's stack.
    esp_alloc::heap_allocator!(size: 124 * 1024);
    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);
    let crashed = crash::take();
    // OK or the timer (set to refresh home while asleep); empty after a reset.
    let cause = esp_hal::system::wakeup_cause();
    let timer_wake = cause.contains(WakeupSource::Timer);
    let woke_by_ok = !cause.is_empty() && !timer_wake;
    let buffers = Buffers::new(p.PSRAM);
    // Before Wi-Fi: an OK that woke us and stays down is a question, recorded while Wi-Fi
    // joins. A timed wake does not listen; OK held then wakes the device again right after.
    #[cfg(screen_server)]
    let upload_tx = buffers.upload_tx;
    #[cfg(screen_server)]
    if (!timer_wake || recorder_test()) && !buffers.recording.is_empty() {
        voice::start(
            voice::Parts {
                i2c: p.I2C0,
                sda: p.GPIO47,
                scl: p.GPIO48,
                i2s: p.I2S0,
                dma: p.DMA_CH0,
                mclk: p.GPIO14,
                bclk: p.GPIO15,
                ws: p.GPIO38,
                dout: p.GPIO45,
                din: p.GPIO16,
                rail: p.GPIO42,
                amp: p.GPIO46,
            },
            buffers.recording,
            woke_by_ok,
            !timer_wake,
        );
    }
    // Wi-Fi starts at boot in the background, so it is usually up by the time a server
    // screen opens. The first poll initialises the radio before the panel is touched, as
    // on the NOTE4C.
    #[cfg(screen_server)]
    let mut net_start = core::pin::pin!(remote::start(
        spawner,
        remote::Parts {
            wifi: p.WIFI,
            sha: p.SHA,
            rsa: p.RSA,
            aes: p.AES,
        },
        if timer_wake {
            Wake::Timer
        } else if woke_by_ok {
            Wake::Button
        } else {
            Wake::Reset
        },
    ));
    // After a crash, start nothing early: the crash may have been in the Wi-Fi start,
    // and the message must reach the panel first.
    #[cfg(screen_server)]
    let net_early = crashed.is_none();
    #[cfg(screen_server)]
    let mut net = if !net_early {
        NetState::Starting
    } else {
        // One poll with the executor's own waker (poll_once's no-op waker panics in the
        // embassy timer queue): yield_now finishes on its second poll.
        match embassy_futures::select::select(net_start.as_mut(), embassy_futures::yield_now())
            .await
        {
            embassy_futures::select::Either::First(r) => NetState::from(r),
            embassy_futures::select::Either::Second(()) => NetState::Starting,
        }
    };
    // That poll also calibrated the radio.
    #[cfg(screen_server)]
    voice::radio_started();
    #[cfg(screen_server)]
    let mut net_up_ms = now_ms();
    #[cfg(not(screen_server))]
    let _ = spawner;
    info!(
        "NOTE4 firmware {} (OK wake {woke_by_ok}, timer wake {timer_wake})",
        env!("CARGO_PKG_VERSION")
    );

    let delay = Delay::new();
    let mut led = Output::new(p.GPIO3, Level::Low, OutputConfig::default()); // on
    let pull_up = InputConfig::default().with_pull(Pull::Up);
    let sampler: &'static Sampler = SAMPLER.init(Sampler::new(
        Input::new(p.GPIO39, pull_up),
        Input::new(p.GPIO18, pull_up),
        Input::new(p.GPIO0, pull_up),
    ));
    let charging_pin = Input::new(p.GPIO2, pull_up);
    let full_pin = Input::new(p.GPIO1, InputConfig::default());
    // With a server, the battery ADC is not even set up until Wi-Fi is up (or before
    // sleep): an ADC read just before Wi-Fi left the NOTE4C without a DHCP lease
    // (docs/ROADMAP.md), and with the ADC configured at boot the NOTE4 could not join.
    let mut battery = BatteryAdc::Idle(p.ADC1, p.GPIO4);
    let read_status = |battery: &mut BatteryAdc, adc: bool| Status {
        battery_mv: if adc { battery.read_mv() } else { None },
        charging: charging_pin.is_low(),
        full: full_pin.is_high(),
        woke_by_ok,
    };
    let mut status = read_status(&mut battery, !cfg!(screen_server));
    info!(
        "battery {:?} mV, charging {}, full {}",
        status.battery_mv, status.charging, status.full
    );

    // Up/Down move on press, not release: a hold (Back, Off) then follows the move.
    let button_cfg = ButtonConfig {
        move_on_press: true,
        ..ButtonConfig::default()
    };

    let spi = Spi::new(
        p.SPI3,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(20))
            .with_mode(SpiMode::_0),
    )
    .expect("SPI config")
    .with_sck(p.GPIO12)
    .with_mosi(p.GPIO13);
    let mut epd = Ssd2683::new(
        spi,
        Output::new(p.GPIO11, Level::High, OutputConfig::default()), // CS
        Output::new(p.GPIO10, Level::High, OutputConfig::default()), // DC
        Output::new(p.GPIO9, Level::High, OutputConfig::default()),  // RST
        Input::new(p.GPIO8, pull_up),                                // BUSY, low = busy
        Output::new(p.GPIO6, Level::Low, OutputConfig::default()),   // panel rail
        // Samples the buttons while the driver waits for the panel.
        ButtonDelay::new(sampler),
        Panel::Mono,
    )
    // 1 ms BUSY polling so the lab's timings are not rounded to 10 ms.
    .with_timing(Timing {
        poll_ms: 1,
        ..Timing::default()
    });

    let frame = FRAME.take();
    let shadow = SHADOW.take();
    let theme = Theme::note4(MonoTextStyle::new(&FONT_10X20, BinaryColor::On));
    let mut ui = Ui {
        nav: Nav::new(&ROOT, theme.rows_per_page()),
        view: None,
        theme,
        presenter: Presenter::new(RefreshPolicy::new(MAX_PARTIALS).with_partial_screens(true)),
        last_event: None,
        levels: [false; 3],
        bundle: buffers.bundle,
        bundle_len: 0,
        bundle_sel: None,
        pressable: None,
        pressing: false,
        home: HOME_BUF.take(),
        home_len: 0,
        home_at_ms: 0,
        next_refresh_s: None,
        error: Label::new(),
        error_detail: Label::new(),
        crash: crashed,
        net_lines: Default::default(),
    };
    if let Some(msg) = &ui.crash {
        error!("previous run panicked: {msg}");
        ui.view = Some(View::Crashed);
    }

    // Fetch a screen (or press a row of it) into `ui.bundle`, starting Wi-Fi first if it
    // is not up yet.
    macro_rules! fetch_now {
        ($src:expr) => {
            fetch_now!($src.id, None)
        };
        ($id:expr, $row:expr) => {{
            let id: &str = $id;
            let row: Option<usize> = $row;
            ui.error_detail.clear();
            #[cfg(screen_server)]
            let result: FetchResult = {
                if let NetState::Starting = net {
                    net = NetState::from(net_start.as_mut().await);
                    #[allow(unused_assignments, reason = "read only by the menu loop")]
                    {
                        net_up_ms = now_ms();
                    }
                }
                match &mut net {
                    NetState::Up(n) => {
                        let r = n
                            .fetch(id, row, &mut ui.bundle[..])
                            .await
                            .map(|f| (f.len, f.next_refresh_s, f.screen));
                        ui.error_detail = n.detail.clone();
                        r
                    }
                    NetState::Failed(why) => Err(why.clone()),
                    NetState::Starting => unreachable!("awaited above"),
                }
            };
            #[cfg(not(screen_server))]
            let result: FetchResult = {
                let _ = (id, row);
                let mut why = Label::new();
                let _ = why.push_str("no server configured");
                Err(why)
            };
            result
        }};
    }

    // Wait a moment. Yields to the network tasks, and drives the Wi-Fi start while it runs.
    #[cfg(screen_server)]
    macro_rules! net_tick {
        () => {
            if net_early && let NetState::Starting = net {
                if let embassy_futures::select::Either::Second(r) = embassy_futures::select::select(
                    Timer::after_millis(BUTTON_POLL_MS.into()),
                    net_start.as_mut(),
                )
                .await
                {
                    net = NetState::from(r);
                    net_up_ms = now_ms();
                }
            } else {
                Timer::after_millis(BUTTON_POLL_MS.into()).await;
            }
        };
    }

    // A timed wake only refreshes home: fetch, one full refresh, sleep again. A failed
    // fetch leaves the panel as it is and tries again later.
    if timer_wake && ui.crash.is_none() && cfg!(screen_server) {
        let ok = {
            let result = fetch_now!(HOME);
            ui.home_loaded(result)
        };
        #[cfg(screen_server)]
        if let NetState::Up(n) = &mut net {
            n.leave().await;
        }
        // No more networking follows, so the battery can be read (for the next wake's
        // X-Battery-mV).
        let battery_mv = battery.read_mv();
        info!("battery {battery_mv:?} mV");
        let sleep_s = if ok {
            if let Err(e) = epd.power_on() {
                error!("panel power: {e:?}");
            }
            ui.draw(frame, &status);
            if let Err(e) = ui.presenter.full(&mut epd, frame, shadow) {
                error!("display: {e:?}");
            }
            let _ = epd.power_off();
            ui.next_refresh_s.unwrap_or(DEFAULT_SLEEP_S)
        } else {
            warn!("home refresh failed: {} {}", ui.error, ui.error_detail);
            RETRY_SLEEP_S
        };
        let (_spi, _cs, _dc, _rst, _busy, mut rail, _delay) = epd.release();
        power::hold_through_sleep(&mut rail);
        led.set_high(); // off
        let sleep_s = sleep_s.clamp(MIN_SLEEP_S, MAX_SLEEP_S);
        info!("home refreshed: {ok}; sleeping {sleep_s} s");
        power::deep_sleep(
            p.LPWR,
            &mut sampler.ok_mut(),
            Some(Duration::from_secs(sleep_s.into())),
        )
    }

    // After a reset, start on home. OK wakes go straight to the menu: home is already
    // on the panel from before the sleep.
    let mut queued: Option<(Source, Option<usize>)> = None;
    if !woke_by_ok && ui.crash.is_none() && cfg!(screen_server) {
        ui.view = Some(View::Loading(HOME));
        queued = Some((HOME, None));
    }

    // OK woke us and is still down: a short press or a question? The recorder decides.
    #[cfg(screen_server)]
    while woke_by_ok && sampler.levels()[2] && !voice::active() && now_ms() < WAKE_HOLD_MS {
        net_tick!();
    }

    // Buttons held at start (OK that woke us, Down that switched us on) count only after
    // they were released.
    let mut buttons = sampler.fresh_buttons(button_cfg);

    if let Err(e) = epd.power_on() {
        error!("panel power: {e:?}");
    }
    // While a question is spoken the panel keeps the home screen from before the sleep.
    #[cfg_attr(not(screen_server), allow(unused_mut, reason = "voice needs a server"))]
    let mut undrawn = voice::active();
    if !undrawn {
        show(&mut ui, &mut epd, frame, shadow, &status, Update::NewScreen);
    }

    let mut session = Session::with_default(now_ms());
    let off = loop {
        // A fetch asked for by the last event (or the start on home): the loading screen
        // is already shown. A pressed row keeps its screen until the answer is there.
        if let Some((src, row)) = queued.take() {
            let result = match (row, ui.pressable.clone()) {
                (Some(row), Some(id)) => fetch_now!(&id, Some(row)),
                _ => fetch_now!(src),
            };
            ui.pressing = false;
            ui.loaded(src, result);
            // Presses while loading are dropped.
            buttons = sampler.fresh_buttons(button_cfg);
            session.touch(now_ms());
            #[cfg(screen_server)]
            {
                ui.net_lines = net_lines(&net, net_up_ms);
            }
            show(&mut ui, &mut epd, frame, shadow, &status, Update::NewScreen);
        }
        // OK held: a question is being recorded, or was during the fetch above.
        #[cfg(screen_server)]
        if voice::active() {
            // Presses from before the hold (made during a refresh or a fetch) are dropped:
            // the answer replaces the screen they were meant for.
            sampler.drain(&mut buttons);
            while buttons.poll(now_ms()).is_some() {}
            // Up or Down cancels. The panel stays as it is: the beeps and the blinking LED
            // tell, and a cancelled question leaves no trace.
            while voice::recording() {
                net_tick!();
                sampler.drain(&mut buttons);
                while let Some(event) = buttons.poll(now_ms()) {
                    if !matches!(event, Event::TalkStart | Event::TalkEnd | Event::Select) {
                        voice::cancel();
                    }
                }
                // Wi-Fi starts once per wake: do not let them talk to nobody.
                if let NetState::Failed(_) = net {
                    voice::cancel();
                }
            }
            let result: Option<FetchResult> = match (voice::take(), &net) {
                (None, _) => None,
                (Some(Err(fault)), _) => {
                    ui.error_detail.clear();
                    Some(Err(label(fault.message())))
                }
                (Some(Ok(_)), NetState::Failed(why)) => {
                    ui.error_detail = label("Sleep and wake the device to retry.");
                    Some(Err(why.clone()))
                }
                (Some(Ok(rec)), _) if rec.frames().len() < zectrix_voice::MIN_FRAMES => None,
                (Some(Ok(rec)), _) => {
                    ui.error_detail.clear();
                    if let NetState::Starting = net {
                        let patience = Timer::after_millis(WIFI_PATIENCE_MS);
                        net = match embassy_futures::select::select(net_start.as_mut(), patience)
                            .await
                        {
                            embassy_futures::select::Either::First(r) => NetState::from(r),
                            embassy_futures::select::Either::Second(()) => {
                                ui.view = Some(View::Asking(Asking::Wifi));
                                show(&mut ui, &mut epd, frame, shadow, &status, Update::NewScreen);
                                NetState::from(net_start.as_mut().await)
                            }
                        };
                        net_up_ms = now_ms();
                    }
                    match &mut net {
                        NetState::Up(n) => {
                            // The answer goes to the bundle buffer; the screens drawn
                            // meanwhile do not need it.
                            let bundle = core::mem::take(&mut ui.bundle);
                            let answer = {
                                let ask = n.ask(rec.frames(), rec.slot(), upload_tx, bundle);
                                // Say so once the server has everything: a refresh blocks
                                // the network for ~0.8 s, which would delay the upload.
                                let tell = async {
                                    while zectrix_net::https::phase()
                                        != zectrix_net::https::Phase::Head
                                    {
                                        Timer::after_millis(50).await;
                                    }
                                    ui.view = Some(View::Asking(Asking::Answer));
                                    show(
                                        &mut ui,
                                        &mut epd,
                                        frame,
                                        shadow,
                                        &status,
                                        Update::NewScreen,
                                    );
                                    core::future::pending::<()>().await;
                                };
                                match embassy_futures::select::select(ask, tell).await {
                                    embassy_futures::select::Either::First(r) => r,
                                    embassy_futures::select::Either::Second(()) => unreachable!(),
                                }
                            };
                            ui.bundle = bundle;
                            ui.bundle_len = 0;
                            ui.error_detail = n.detail.clone();
                            match answer {
                                Ok(f) => Some(Ok((f.len, f.next_refresh_s, f.screen))),
                                Err(e) => match e.last_answer_after_ms {
                                    None => Some(Err(e.why)),
                                    // Never sent twice: it may have added an event.
                                    Some(wait_ms) => {
                                        ui.error = e.why.clone();
                                        ui.view = Some(View::Asking(Asking::Lost));
                                        show(
                                            &mut ui,
                                            &mut epd,
                                            frame,
                                            shadow,
                                            &status,
                                            Update::NewScreen,
                                        );
                                        Timer::after_millis(wait_ms).await;
                                        let last = fetch_now!(VOICE);
                                        if last.is_err() {
                                            ui.error_detail = e.why;
                                        }
                                        Some(last)
                                    }
                                },
                            }
                        }
                        NetState::Failed(why) => {
                            ui.error_detail = label("Sleep and wake the device to retry.");
                            Some(Err(why.clone()))
                        }
                        NetState::Starting => unreachable!("awaited above"),
                    }
                }
            };
            session.touch(now_ms());
            if let Some(result) = result {
                ui.loaded(VOICE, result);
                // Presses while waiting are dropped.
                buttons = sampler.fresh_buttons(button_cfg);
                undrawn = true;
            }
            if core::mem::take(&mut undrawn) {
                ui.net_lines = net_lines(&net, net_up_ms);
                show(&mut ui, &mut epd, frame, shadow, &status, Update::NewScreen);
            }
        }
        sampler.drain(&mut buttons);
        ui.levels = sampler.levels();
        let t = now_ms();
        // Apply every event first and refresh once: presses made during a refresh are
        // logged by the sampler and arrive here together.
        let mut redraw: Option<Update> = None;
        let mut leave = None;
        while let Some(event) = buttons.poll(t) {
            session.touch(t);
            info!("button {event:?}");
            // A hold the main loop saw too late to tell from a short press must not act on
            // a row while the question is recorded.
            if event == Event::Select && voice::active() {
                continue;
            }
            match ui.handle(event) {
                Effect::None => {}
                Effect::Redraw(update) => {
                    redraw = Some(match (redraw, update) {
                        (Some(Update::NewScreen), _) | (_, Update::NewScreen) => Update::NewScreen,
                        _ => Update::Change,
                    });
                }
                Effect::FullRefresh => {
                    ui.draw(frame, &status);
                    if let Err(e) = ui.presenter.full(&mut epd, frame, shadow) {
                        error!("display: {e:?}");
                    }
                    redraw = None;
                }
                Effect::Fetch(src) => {
                    ui.view = Some(View::Loading(src));
                    ui.error_detail.clear();
                    show(&mut ui, &mut epd, frame, shadow, &status, Update::NewScreen);
                    queued = Some((src, None));
                    redraw = None;
                    break;
                }
                Effect::Press(src, row) => {
                    // Mark the row before the request: the answer takes seconds.
                    ui.pressing = true;
                    redraw = Some(Update::Change);
                    queued = Some((src, Some(row)));
                    break;
                }
                Effect::Lab => {
                    // The lab uses OK held itself.
                    if !voice::disarm() {
                        continue;
                    }
                    let ok = sampler.ok();
                    let mut lab_buttons = lab::Buttons::new(sampler.up(), sampler.down(), &ok);
                    lab::run(&mut epd, frame, shadow, &mut lab_buttons, &delay);
                    // The lab ends with a full refresh of its own screen, and read the
                    // pins itself.
                    ui.presenter.policy_mut().shadow_restored();
                    voice::arm();
                    buttons = sampler.fresh_buttons(button_cfg);
                    session.touch(now_ms());
                    redraw = Some(Update::NewScreen);
                    break;
                }
                Effect::Sleep => leave = Some(false),
                Effect::Off => leave = Some(true),
            }
            if leave.is_some() {
                break;
            }
        }
        if let Some(off) = leave {
            break off;
        }
        if let Some(update) = redraw {
            #[cfg(screen_server)]
            {
                ui.net_lines = net_lines(&net, net_up_ms);
            }
            #[cfg(not(screen_server))]
            {
                ui.net_lines = Default::default();
                let _ = ui.net_lines[0].push_str("No server configured");
                let _ = ui.net_lines[1].push_str("(SCREEN_URL, see build.rs)");
            }
            if ui.view == Some(View::Info) {
                #[cfg(screen_server)]
                let adc = matches!(net, NetState::Up(_));
                #[cfg(not(screen_server))]
                let adc = true;
                status = read_status(&mut battery, adc);
            }
            show(&mut ui, &mut epd, frame, shadow, &status, update);
        }
        // OK held at the last moment wins over the sleep.
        if session.should_sleep(t) && voice::disarm() {
            break false;
        }
        #[cfg(screen_server)]
        net_tick!();
        #[cfg(not(screen_server))]
        Timer::after_millis(BUTTON_POLL_MS.into()).await;
    };

    // From here on OK held does not record (and does not beep). If it is still held at the
    // end, it wakes the device at once and records then.
    voice::shut_down().await;

    // Last screen: home (fetched again if it is stale), else the sleep screen, with a
    // clean full refresh so the image stays sharp while asleep. Then wake on the
    // server's X-Next-Refresh to refresh home.
    let mut sleep_s: Option<u32> = None;
    if !off && cfg!(screen_server) {
        #[cfg(screen_server)]
        let net_ok = !matches!(net, NetState::Failed(_));
        #[cfg(not(screen_server))]
        let net_ok = false;
        let stale = ui.home_len == 0 || now_ms() - ui.home_at_ms > HOME_STALE_MS;
        if stale && net_ok {
            let result = fetch_now!(HOME);
            ui.home_loaded(result);
        }
        let fresh = ui.home_len > 0 && now_ms() - ui.home_at_ms <= HOME_STALE_MS;
        sleep_s = Some(if fresh {
            let waited = ((now_ms() - ui.home_at_ms) / 1000) as u32;
            ui.next_refresh_s
                .unwrap_or(DEFAULT_SLEEP_S)
                .saturating_sub(waited)
        } else {
            RETRY_SLEEP_S
        });
    }
    #[cfg(screen_server)]
    if let NetState::Up(n) = &mut net {
        n.leave().await;
    }
    // No more networking follows, so the battery can be read.
    status = read_status(&mut battery, true);
    let last = if off {
        View::Off
    } else if ui.home_len > 0 {
        View::Home
    } else {
        View::Asleep
    };
    // Home already on the panel after a full refresh: nothing to redraw.
    let clean = ui.view == Some(View::Home) && !ui.presenter.policy().full_before_sleep();
    ui.view = Some(last);
    if !(last == View::Home && clean) {
        ui.draw(frame, &status);
        if let Err(e) = ui.presenter.full(&mut epd, frame, shadow) {
            error!("display: {e:?}");
        }
    }
    let _ = epd.power_off();
    let (_spi, _cs, _dc, _rst, _busy, mut rail, _delay) = epd.release();
    power::hold_through_sleep(&mut rail);
    led.set_high(); // off

    if off {
        info!("switching off");
        // Wait for Down to be released, or it would switch the device on again.
        while sampler.down().is_low() {
            delay.delay_millis(BUTTON_POLL_MS);
        }
        latch.release();
        // Still running: USB power keeps the board on. Sleep instead.
        delay.delay_millis(500);
        warn!("still powered (USB?), sleeping instead");
    }
    let timeout = sleep_s.map(|s| {
        let s = s.clamp(MIN_SLEEP_S, MAX_SLEEP_S);
        info!("sleeping {s} s; OK wakes");
        Duration::from_secs(s.into())
    });
    if timeout.is_none() {
        info!("sleeping; OK wakes");
    }
    power::deep_sleep(p.LPWR, &mut sampler.ok_mut(), timeout)
}

//! Wi-Fi station bring-up: associate, start embassy-net, wait for a DHCP lease.
//!
//! This connects once (with retries) and reports timings, which is what a device that
//! wakes, fetches and sleeps again needs. There is no reconnect task: an app that stays
//! awake calls [`reconnect`] when a fetch fails.

use embassy_executor::Spawner;
use embassy_net::{Ipv4Address, Runner, Stack, StackResources};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_hal::peripherals::WIFI;
use esp_radio::wifi::{
    AuthenticationMethod, AuthenticationMethodConfig, Config, ConnectionError, ControllerConfig,
    DisconnectReason, Interface, WifiController, scan::ScanConfig, sta::StationConfig,
};
use log::{info, warn};
use static_cell::StaticCell;

use crate::counting::Counting;
use crate::report::HintUse;

/// Maximum transmit power in 0.25 dBm steps. esp-radio defaults to 20 (5 dBm), which
/// access points often do not hear: on the NOTE4C, 15 dBm (60) gave runs with an empty
/// scan and `AuthenticationExpired`. 80 = 20 dBm is ESP-IDF's default and what the
/// mbedtls-rs ESP example uses. (esp-radio's docs mention auth failures above ~65 on
/// some hardware; if that shows up here, step down.)
const MAX_TX_POWER: i8 = 80;

/// A connected station. Keep it alive while the network is used: dropping the
/// controller stops Wi-Fi.
pub struct Link {
    pub stack: Stack<'static>,
    pub controller: &'static mut WifiController<'static>,
    pub ip: Ipv4Address,
    /// Received signal strength of the access point, in dBm.
    pub rssi: Option<i32>,
    pub channel: u8,
    /// The access point joined; pass it back as a [`Hint`] after the next wake.
    pub bssid: [u8; 6],
    /// Whether the join went straight to the hinted access point.
    pub hint: HintUse,
    /// Association attempts, the hinted one included.
    pub attempts: u8,
    /// Number of the last failure's reason (see [`crate::report::JoinReport`]).
    pub last_reason: u16,
    /// Time from start until association succeeded.
    pub associate_ms: u32,
    /// Time from association until the DHCP lease.
    pub dhcp_ms: u32,
}

/// What the station saw while trying to associate, for diagnostics on the panel.
#[derive(Clone, Copy, Debug, Default)]
pub struct Survey {
    /// Access points with our SSID in the scan.
    pub matches: u8,
    /// The strongest of them: channel, signal in dBm, advertised security.
    pub best: Option<(u8, i8, Option<AuthenticationMethod>)>,
    /// Access points of any SSID in the scan.
    pub total: u8,
    pub attempts: u8,
    /// The scan itself failed (so `total` = 0 says nothing about the air).
    pub scan_failed: bool,
    /// Reason the access point gave for the last failed attempt.
    pub last_reason: Option<DisconnectReason>,
    /// After association: signal in dBm, whether embassy-net saw the link come up, and
    /// whether the station was still associated when DHCP gave up.
    pub rssi: Option<i32>,
    pub link_up: bool,
    pub still_associated: bool,
}

/// Why the station did not come up.
#[derive(Clone, Copy, Debug)]
pub enum WifiError {
    /// The SSID or password does not fit esp-radio's limits.
    BadCredentials,
    /// The Wi-Fi driver did not start.
    Driver,
    /// No association within the timeout (wrong password, AP out of range, …).
    Associate(Survey),
    /// Associated, but no DHCP lease within the timeout.
    Dhcp(Survey),
}

/// The access point joined last time. Joining it directly skips the driver's search of all
/// channels.
#[derive(Clone, Copy, Debug)]
pub struct Hint {
    pub channel: u8,
    pub bssid: [u8; 6],
}

/// How long a hinted join may take before falling back to a full scan.
const HINT_TIMEOUT: Duration = Duration::from_secs(4);
/// One attempt without a hint. The driver's search takes up to ~2.5 s of it.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(8);
const RETRY_PAUSE: Duration = Duration::from_millis(500);
/// The diagnostic scan usually takes ~2 s.
const SCAN_TIMEOUT: Duration = Duration::from_secs(5);
const LEAVE_TIMEOUT: Duration = Duration::from_millis(500);
/// Wait for a lease before associating again: two DISCOVERs and their answers.
const LEASE_PATIENCE: Duration = Duration::from_secs(9);

static RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();
// Static so that an early return never drops the controller (which would stop Wi-Fi)
// while the embassy-net runner still drives the interface.
static CONTROLLER: StaticCell<WifiController<'static>> = StaticCell::new();

/// Connect to `ssid` with a WPA2 (or WPA2/WPA3 mixed) `password` and wait for an IPv4 lease.
///
/// `timeout` bounds association and DHCP separately. Can be called once per boot.
///
/// Do not keep an ADC entropy source (`esp_hal::rng::TrngSource`) alive while calling
/// this: like ESP-IDF's `bootloader_random_enable`, it shares the RF/ADC path and the
/// radio then hears nothing (a scan finds zero access points). The running radio is an
/// entropy source itself, so `esp_hal::rng::Trng::try_new()` works after this returns.
pub async fn connect(
    spawner: Spawner,
    wifi: WIFI<'static>,
    ssid: &str,
    password: &str,
    timeout: Duration,
    hint: Option<Hint>,
) -> Result<Link, WifiError> {
    let t0 = Instant::now();
    let station = StationConfig::default()
        .with_ssid(ssid.try_into().map_err(|_| WifiError::BadCredentials)?)
        // This is the weakest security the driver accepts. WPA2 is ESP-IDF's recommended
        // threshold; WPA2/WPA3 mixed networks are still joined (PMF is enabled).
        .with_authentication(AuthenticationMethodConfig::Wpa2Personal(
            password.try_into().map_err(|_| WifiError::BadCredentials)?,
        ));
    let initial = match hint {
        Some(h) => station.clone().with_channel(h.channel).with_bssid(h.bssid),
        None => station.clone(),
    };
    let controller = WifiController::new(
        wifi,
        ControllerConfig::default().with_initial_config(Config::Station(initial)),
    )
    .map_err(|_| WifiError::Driver)?;
    let controller = CONTROLLER.init(controller);
    if controller.set_max_tx_power(MAX_TX_POWER).is_err() {
        warn!("wifi: could not raise TX power");
    }

    // The radio is running now, so the hardware RNG produces true random numbers.
    let rng = esp_hal::rng::Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    let (stack, runner) = embassy_net::new(
        Counting(Interface::station()),
        embassy_net::Config::dhcpv4(dhcp_config()),
        RESOURCES.init(StackResources::new()),
        seed,
    );
    spawner.spawn(net_task(runner).map_err(|_| WifiError::Driver)?);

    let mut survey = Survey::default();
    // The access point of the last wake first, on its channel only.
    let mut joined = None;
    if hint.is_some() {
        survey.attempts = 1;
        match join_once(controller, HINT_TIMEOUT).await {
            Ok(info) => joined = Some(info),
            Err(reason) => {
                survey.last_reason = reason;
                warn!("wifi: hinted join failed: {reason:?}");
                if controller.set_config(&Config::Station(station)).is_err() {
                    return Err(WifiError::Driver);
                }
            }
        }
    }
    let hint_use = match (hint, joined) {
        (None, _) => HintUse::None,
        (Some(_), Some(_)) => HintUse::Joined,
        (Some(_), None) => HintUse::Failed,
    };
    let info = match joined {
        Some(info) => info,
        None => full_join(controller, ssid, timeout, &mut survey).await?,
    };
    let associate_ms = t0.elapsed().as_millis() as u32;
    info!(
        "wifi: associated on channel {} in {associate_ms} ms, attempt {}, hint {hint_use:?}",
        info.channel, survey.attempts
    );
    finish(
        stack,
        controller,
        info,
        associate_ms,
        hint_use,
        timeout,
        survey,
    )
    .await
}

/// smoltcp repeats a lost DISCOVER after 10 s and a lost REQUEST after 5 s, so one lost
/// frame costs that much of a wake. A repeated DISCOVER has a new id and the answer to the
/// old one is ignored, so leave routers that check the address first (up to 3 s) their time.
fn dhcp_config() -> embassy_net::DhcpConfig {
    let mut dhcp = embassy_net::DhcpConfig::default();
    dhcp.retry_config.discover_timeout = smoltcp::time::Duration::from_secs(4);
    dhcp.retry_config.initial_request_timeout = smoltcp::time::Duration::from_secs(1);
    dhcp
}

/// The access point a join ended at.
#[derive(Clone, Copy, Debug)]
struct Joined {
    channel: u8,
    bssid: [u8; 6],
}

/// One association, with a limit of its own: the driver drops events when its queue is
/// full, and `connect_async` would then wait forever. On failure nothing is in progress any
/// more, and the reason is the access point's or driver's, if one was given.
async fn join_once(
    controller: &mut WifiController<'static>,
    limit: Duration,
) -> Result<Joined, Option<DisconnectReason>> {
    match with_timeout(limit, controller.connect_async()).await {
        Ok(Ok(info)) => Ok(Joined {
            channel: info.channel,
            bssid: info.bssid,
        }),
        Ok(Err(ConnectionError::Failed(info))) => Err(Some(info.reason)),
        Ok(Err(e)) => {
            warn!("wifi: connect: {e:?}");
            Err(None)
        }
        Err(_) => {
            // Joined, but the event was lost?
            if controller.is_connected()
                && let Ok(ap) = controller.ap_info()
            {
                return Ok(Joined {
                    channel: ap.channel,
                    bssid: ap.bssid,
                });
            }
            leave(controller).await;
            Err(None)
        }
    }
}

/// Join by SSID, retrying until `timeout`. The driver searches the channels itself, so the
/// first attempt starts at once. Only when it fails does a scan of our own follow, once: it
/// tells whether the network is visible, on which channel and with which security.
async fn full_join(
    controller: &mut WifiController<'static>,
    ssid: &str,
    timeout: Duration,
    survey: &mut Survey,
) -> Result<Joined, WifiError> {
    let joined = with_timeout(timeout + SCAN_TIMEOUT, async {
        let mut scanned = false;
        loop {
            survey.attempts = survey.attempts.saturating_add(1);
            match join_once(controller, ATTEMPT_TIMEOUT).await {
                Ok(info) => break info,
                Err(reason) => {
                    warn!("wifi: attempt {} failed: {reason:?}", survey.attempts);
                    survey.last_reason = reason;
                }
            }
            Timer::after(RETRY_PAUSE).await;
            if !scanned {
                scanned = true;
                scan(controller, ssid, survey).await;
            }
        }
    })
    .await;
    joined.map_err(|_| WifiError::Associate(*survey))
}

/// Scan all channels into `survey`.
async fn scan(controller: &mut WifiController<'static>, ssid: &str, survey: &mut Survey) {
    let config = ScanConfig::default().with_max(30);
    match with_timeout(SCAN_TIMEOUT, controller.scan_async(&config)).await {
        Ok(Ok(aps)) => {
            survey.total = aps.len().min(255) as u8;
            for ap in aps.iter().filter(|ap| ap.ssid.as_str() == ssid) {
                survey.matches += 1;
                if survey
                    .best
                    .is_none_or(|(_, rssi, _)| ap.signal_strength > rssi)
                {
                    survey.best = Some((ap.channel, ap.signal_strength, ap.auth_method));
                }
            }
            info!(
                "wifi: scan {} APs, {} match: {:?}",
                survey.total, survey.matches, survey.best
            );
        }
        other => {
            survey.scan_failed = true;
            warn!("wifi: scan failed: {:?}", other.map(|r| r.map(|_| ())));
        }
    }
}

/// Tell the access point that we leave, and wait briefly until it is sent. Do this before
/// deep sleep: otherwise the access point keeps the old association, and one with
/// protected management frames first questions that dead station before it accepts the
/// next join.
pub async fn leave(controller: &mut WifiController<'static>) {
    let _ = with_timeout(LEAVE_TIMEOUT, controller.disconnect_async()).await;
}

/// Wait for the DHCP lease after association. Without one for [`LEASE_PATIENCE`], associate
/// again: a link that carries no frames does not heal by waiting.
async fn finish(
    stack: Stack<'static>,
    controller: &'static mut WifiController<'static>,
    mut info: Joined,
    associate_ms: u32,
    hint: HintUse,
    timeout: Duration,
    mut survey: Survey,
) -> Result<Link, WifiError> {
    let t1 = Instant::now();
    survey.rssi = controller.rssi().ok();
    // DHCP gets longer than association: some routers answer the first DISCOVER slowly.
    let lease = with_timeout(timeout + Duration::from_secs(10), async {
        loop {
            let since = Instant::now();
            while since.elapsed() < LEASE_PATIENCE {
                survey.link_up |= stack.is_link_up();
                if let Some(cfg) = stack.config_v4() {
                    return cfg.address.address();
                }
                Timer::after(Duration::from_millis(50)).await;
            }
            warn!("wifi: no lease yet, joining again");
            leave(controller).await;
            survey.attempts = survey.attempts.saturating_add(1);
            match join_once(controller, ATTEMPT_TIMEOUT).await {
                Ok(again) => info = again,
                Err(reason) => survey.last_reason = reason,
            }
        }
    })
    .await;
    let ip = match lease {
        Ok(ip) => ip,
        Err(_) => {
            survey.still_associated = controller.is_connected();
            survey.best = survey
                .best
                .map(|(_, rssi, auth)| (info.channel, rssi, auth));
            warn!("wifi: no DHCP lease: {survey:?}");
            return Err(WifiError::Dhcp(survey));
        }
    };
    let dhcp_ms = t1.elapsed().as_millis() as u32;
    let rssi = controller.rssi().ok();
    info!("wifi: {ip} after {dhcp_ms} ms, rssi {rssi:?}");

    Ok(Link {
        stack,
        controller,
        ip,
        rssi,
        channel: info.channel,
        bssid: info.bssid,
        hint,
        attempts: survey.attempts,
        last_reason: survey.last_reason.map_or(0, reason_code),
        associate_ms,
        dhcp_ms,
    })
}

/// The number behind a reason (IEEE 802.11 below 200, ESP-IDF's `wifi_err_reason_t` above);
/// 1 (unspecified) for those that a home network does not give.
fn reason_code(reason: DisconnectReason) -> u16 {
    use DisconnectReason as R;
    match reason {
        R::AuthenticationExpired => 2,
        R::AuthenticationLeave => 3,
        R::DisassociatedDueToInactivity => 4,
        R::AssociationTooMany => 5,
        R::Class2FrameFromNonAuthenticatedStation => 6,
        R::Class3FrameFromNonAssociatedStation => 7,
        R::AssociationLeave => 8,
        R::AssociationNotAuthenticated => 9,
        R::BssTransitionDisassociated => 12,
        R::MicFailure => 14,
        R::FourWayHandshakeTimeout => 15,
        R::MissingAcks => 34,
        R::Timeout => 39,
        R::BeaconTimeout => 200,
        R::NoAccessPointFound => 201,
        R::AuthenticationFailed => 202,
        R::AssociationFailed => 203,
        R::HandshakeTimeout => 204,
        R::ConnectionFailed => 205,
        R::AccessPointTsfReset => 206,
        R::Roaming => 207,
        R::AssociationComebackTimeTooLong => 208,
        R::SaQueryTimeout => 209,
        R::NoAccessPointFoundWithCompatibleSecurity => 210,
        R::NoAccessPointFoundInAuthmodeThreshold => 211,
        R::NoAccessPointFoundInRssiThreshold => 212,
        _ => 1,
    }
}

/// Join again if the station lost its access point, and wait for a lease. Returns whether
/// the network is up; `timeout` bounds the whole attempt.
pub async fn reconnect(
    stack: Stack<'static>,
    controller: &mut WifiController<'static>,
    timeout: Duration,
) -> bool {
    with_timeout(timeout, async {
        while !controller.is_connected() {
            if let Err(e) = controller.connect_async().await {
                warn!("wifi: reconnect failed: {e:?}");
                Timer::after(Duration::from_millis(1000)).await;
            }
        }
        stack.wait_config_up().await;
    })
    .await
    .is_ok()
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Counting<Interface>>) -> ! {
    runner.run().await
}

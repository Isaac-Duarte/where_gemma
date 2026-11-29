//! UPower and power-profiles over the system bus, feeding the battery policy
//! (`config::power`).

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use futures_lite::StreamExt as _;

use crate::config::power::Power;
use crate::index::control::Control;

/// How long startup waits for UPower's first reading before assuming AC and continuing.
const STARTUP_WAIT: Duration = Duration::from_secs(2);
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);
const HEALTHY_RUN: Duration = Duration::from_secs(60);

#[zbus::proxy(
    interface = "org.freedesktop.UPower",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower"
)]
trait UPower {
    #[zbus(property)]
    fn on_battery(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.UPower.Device",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower/devices/DisplayDevice"
)]
trait Battery {
    #[zbus(property)]
    fn percentage(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn is_present(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.UPower.PowerProfiles",
    default_service = "org.freedesktop.UPower.PowerProfiles",
    default_path = "/org/freedesktop/UPower/PowerProfiles"
)]
trait PowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> zbus::Result<String>;
}

/// Feeds power changes to `ctl`, reconnecting with backoff if UPower restarts. Waits briefly for
/// the first reading so the indexer and clipboard embedder don't start in `Mode::Full` while on battery.
pub fn watch(ctl: Arc<Control>) {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    std::thread::Builder::new()
        .name("power".into())
        .spawn(move || {
            let mut backoff = RETRY_MIN;
            let mut notified = false;
            loop {
                let started = Instant::now();
                let res = zbus::block_on(follow(&ctl, (!notified).then_some(&ready_tx)));
                if !notified {
                    let _ = ready_tx.try_send(());
                    notified = true;
                }
                if started.elapsed() >= HEALTHY_RUN {
                    backoff = RETRY_MIN;
                }
                match res {
                    Ok(()) => eprintln!("where-gemma: UPower stream ended; reconnecting"),
                    Err(e) => eprintln!(
                        "where-gemma: no UPower ({e}); retrying in {} s",
                        backoff.as_secs()
                    ),
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(RETRY_MAX);
            }
        })
        .expect("spawn power watcher");
    let _ = ready_rx.recv_timeout(STARTUP_WAIT);
}

async fn follow(ctl: &Control, mut ready: Option<&mpsc::SyncSender<()>>) -> zbus::Result<()> {
    let c = zbus::Connection::system().await?;
    let up = UPowerProxy::new(&c).await?;
    let bat = BatteryProxy::new(&c).await?;
    let pp = PowerProfilesProxy::new(&c).await?;
    // PropertiesChanged signals; the proxies cache values, so reads below don't hit the bus.
    let mut changes = up
        .receive_on_battery_changed()
        .await
        .map(drop)
        .or(bat.receive_percentage_changed().await.map(drop))
        .or(bat.receive_is_present_changed().await.map(drop))
        // power-profiles may be absent; that stream just never yields.
        .or(pp.receive_active_profile_changed().await.map(drop));
    let mut first = true;
    loop {
        let p = Power {
            on_battery: up.on_battery().await? && bat.is_present().await.unwrap_or(false),
            percent: bat.percentage().await.unwrap_or(100.0),
            saver: pp.active_profile().await.is_ok_and(|s| s == "power-saver"),
        };
        let mode = ctl.set_power(p);
        if let Some(tx) = ready.take() {
            let _ = tx.try_send(());
        }
        if std::mem::take(&mut first) {
            eprintln!("where-gemma: power {p:?} -> {mode:?}");
        }
        if changes.next().await.is_none() {
            return Ok(());
        }
    }
}

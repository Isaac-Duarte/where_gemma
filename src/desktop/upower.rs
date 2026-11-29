//! UPower and power-profiles over the system bus, feeding the battery policy
//! (`config::power`).

use std::sync::Arc;

use futures_lite::StreamExt as _;

use crate::config::power::Power;
use crate::index::control::Control;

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

/// Feeds power changes to `ctl` until the bus goes away. Without UPower, `ctl` stays on AC.
pub fn watch(ctl: Arc<Control>) {
    std::thread::Builder::new()
        .name("power".into())
        .spawn(move || {
            if let Err(e) = zbus::block_on(follow(&ctl)) {
                eprintln!("where-gemma: no UPower ({e}); indexing as if on AC");
            }
        })
        .expect("spawn power watcher");
}

async fn follow(ctl: &Control) -> zbus::Result<()> {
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
        if std::mem::take(&mut first) {
            eprintln!("where-gemma: power {p:?} -> {mode:?}");
        }
        if changes.next().await.is_none() {
            return Ok(());
        }
    }
}

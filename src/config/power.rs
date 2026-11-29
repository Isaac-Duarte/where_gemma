//! Battery policy: UPower and power-profiles over the system bus, signal-driven, decide how much
//! the indexer may do. See "Battery policy state machine" in docs/research/desktop-and-power.md.

use std::sync::Arc;

use futures_lite::StreamExt as _;

use crate::index::indexer::Control;

/// The battery settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// On battery at or above this, heavy work and the catch-up walk still run.
    pub full_above: f64,
    /// On battery below this, indexing stops.
    pub pause_below: f64,
    /// No indexing at all on battery.
    pub plugged_in_only: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            full_above: 80.0,
            pause_below: 20.0,
            plugged_in_only: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Everything, including the catch-up walk.
    Full,
    /// Only changed files that aren't `extract::heavy`; the rest waits for Full.
    Light,
    /// Battery is low: no indexing.
    LowPaused,
    /// On battery with `plugged_in_only` set: no indexing.
    Unplugged,
    /// The schedule says off.
    ScheduledOff,
    /// The user paused indexing.
    UserPaused,
    /// Paused for a while, by the user.
    Snoozed,
}

impl Mode {
    /// Whether any indexing happens.
    pub fn runs(self) -> bool {
        matches!(self, Self::Full | Self::Light)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Power {
    /// On battery with a battery present.
    pub on_battery: bool,
    pub percent: f64,
    /// The user chose the power-saver profile.
    pub saver: bool,
}

/// No UPower (a desktop, no system bus) reads as AC.
impl Default for Power {
    fn default() -> Self {
        Self {
            on_battery: false,
            percent: 100.0,
            saver: false,
        }
    }
}

/// The next mode. `prev` gives hysteresis so gauge jitter around the limits doesn't flap.
pub fn next(prev: Mode, p: Power, user_paused: bool, limits: Limits) -> Mode {
    if user_paused {
        return Mode::UserPaused;
    }
    if !p.on_battery {
        return if p.saver { Mode::Light } else { Mode::Full };
    }
    if limits.plugged_in_only {
        return Mode::Unplugged;
    }
    let pause = limits.pause_below + if prev == Mode::LowPaused { 5.0 } else { 0.0 };
    let full = limits.full_above - if prev == Mode::Full { 2.0 } else { 0.0 };
    if p.percent < pause {
        Mode::LowPaused
    } else if p.saver || p.percent < full {
        Mode::Light
    } else {
        Mode::Full
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use Mode::*;

    fn next(prev: Mode, p: Power, user_paused: bool) -> Mode {
        super::next(prev, p, user_paused, Limits::default())
    }

    fn bat(percent: f64) -> Power {
        Power {
            on_battery: true,
            percent,
            saver: false,
        }
    }

    #[test]
    fn transitions() {
        let ac = Power::default();
        assert_eq!(next(Full, ac, false), Full);
        assert_eq!(next(Full, ac, true), UserPaused);
        assert_eq!(next(UserPaused, ac, false), Full);
        assert_eq!(next(Full, Power { saver: true, ..ac }, false), Light);

        // Unplug at 90%: still Full; Light below 78%, back to Full only at 80%.
        assert_eq!(next(Full, bat(90.0), false), Full);
        assert_eq!(next(Full, bat(79.0), false), Full);
        assert_eq!(next(Full, bat(77.0), false), Light);
        assert_eq!(next(Light, bat(79.0), false), Light);
        assert_eq!(next(Light, bat(80.0), false), Full);
        assert_eq!(
            next(
                Full,
                Power {
                    saver: true,
                    ..bat(90.0)
                },
                false
            ),
            Light
        );

        // Below 20% pauses; leaving needs 25% or AC.
        assert_eq!(next(Light, bat(19.0), false), LowPaused);
        assert_eq!(next(LowPaused, bat(22.0), false), LowPaused);
        assert_eq!(next(LowPaused, bat(25.0), false), Light);
        assert_eq!(next(LowPaused, ac, false), Full);
        assert_eq!(next(LowPaused, bat(10.0), true), UserPaused);
        assert_eq!(next(UserPaused, bat(10.0), false), LowPaused);

        // The user's own limits.
        let limits = Limits {
            full_above: 50.0,
            pause_below: 0.0,
            ..Limits::default()
        };
        assert_eq!(super::next(Light, bat(60.0), false, limits), Full);
        assert_eq!(super::next(Light, bat(1.0), false, limits), Light);
    }

    #[test]
    fn plugged_in_only_pauses_on_any_battery_level_and_lets_go_when_off() {
        let only = Limits {
            plugged_in_only: true,
            ..Limits::default()
        };
        let with = |prev, p| super::next(prev, p, false, only);
        assert_eq!(with(Full, bat(100.0)), Unplugged);
        assert_eq!(with(Unplugged, bat(5.0)), Unplugged);
        assert_eq!(with(Unplugged, Power::default()), Full);
        assert_eq!(super::next(Unplugged, bat(90.0), true, only), UserPaused);
        // Switched off between 20% and 25%: no low-battery hysteresis carries over.
        assert_eq!(with(LowPaused, bat(22.0)), Unplugged);
        assert_eq!(next(Unplugged, bat(22.0), false), Light);
    }
}

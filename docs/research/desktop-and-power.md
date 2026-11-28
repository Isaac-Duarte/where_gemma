# Desktop integration and power: research notes

Researched 2026-11-28 for where-gemma at commit `7c21616`. The target is Aurora (Fedora 44), KDE
Plasma 6.8 / KWin 6.8.2 on Wayland, on an Apple M5 Pro laptop (aarch64, "aurora" DRM driver, Mesa
26.3 Borealis Vulkan). Facts marked **live** were read from this machine, read-only. Facts marked
**src** come from source code in `~/.cargo/registry` or upstream repos. Everything else carries a
link or is marked **unverified**.

The most useful finding: **every D-Bus crate we need is already compiled into the binary.**
gpui-kit 0.10 pulls `zbus 5.19` (async-io), `ashpd 0.13.13`, `futures-util`, `toml 1.2`, `serde`
and `libc` (`cargo tree -i zbus@5.19.0`). Adding `zbus = "5"`, `ashpd = "0.13"` and `ksni = "0.3"`
as direct dependencies costs a few feature flags and no new D-Bus stack. **Pin `ashpd` to 0.13**,
not 0.14: 0.14 moved to zbus 6, and ksni 0.3.8 is still on zbus 5.

## Decisions

| Topic | Recommendation | Crate@version / mechanism | Why |
|---|---|---|---|
| Battery state | Subscribe to UPower `OnBattery` plus DisplayDevice `Percentage`/`IsPresent` through `PropertiesChanged`. No polling. | `zbus@5` (already in the tree), system bus | DE-agnostic (works on Plasma and Hyprland, both on this machine). UPower 1.91.5 is live. |
| Power-saver | Treat `ActiveProfile == "power-saver"` as "battery, light mode". | `org.freedesktop.UPower.PowerProfiles` (served by **tuned-ppd** here) | One more property on the same connection. Skip the PowerDevil API (KDE-only). |
| Background CPU | `nice 19` + `SCHED_IDLE` on the **indexer thread** only. Leave the unit's CPU weight alone. Skip ioprio. | `libc::setpriority` / `sched_setscheduler` (pid 0 = calling thread) | Keeps indexing from stealing CPU from the launcher. NVMe uses the `none` scheduler, so ioprio and `IOWeight=` do nothing (live). |
| Wakeups | Replace the 500 ms `wait_while_paused` poll with a blocking wait. Ignore `Access` events. Batch embeds on battery. | std `Condvar` or a channel | The poll and inotify `OPEN` events are the main idle wakeups in our own code. |
| inotify | Keep `notify` 8 recursive watches. Handle `need_rescan()` and `MaxFilesWatch` by setting a "rescan" flag that runs the existing reconcile walk. | `notify@8.2` | Limit is 540,480 here; we use 180 and the whole user 2,971 (live). |
| Tray | StatusNotifierItem with a menu, a tooltip for progress, and an overlay icon when paused. | `ksni@0.3.8`, `default-features = false, features = ["async-io"]` | Same zbus 5. 0.3.7 added `current_xdg_activation_token()`. |
| Global shortcut | XDG GlobalShortcuts portal. One-time KDE confirmation dialog, persists in kglobalaccel. Keep the socket toggle as a fallback. | `ashpd@0.13` feature `global_shortcuts`, on its **own** connection after `register_host_app_with_connection` | Portal v2 is live (with `ConfigureShortcuts`). Works on Hyprland too. Needs a reverse-DNS app id and a matching `.desktop` file. |
| Autostart | systemd user service, `WantedBy=graphical-session.target`, `Restart=on-failure`, modeled on `kde-baloo.service`. | `~/.config/systemd/user/where-gemma.service` | Gets restart on crash and journald logs; Wayland env is already imported into the user manager (live). |
| Install | `make install` (`just` is not installed on the host; `make` is). Builds in the toolbox, installs to `~/.local`. | Makefile | Aurora's `/usr` is read-only; systemd's PATH lacks `~/.local/bin`, so use absolute paths. |
| Launcher | `KeyboardInteractivity::OnDemand`, close on deactivation, `display_id: None` (KWin puts it on the active output). | gpui-kit `LayerShellOptions` | KWin treats Exclusive and OnDemand the same (a bool, **src**), so Exclusive gains nothing on KWin and grabs the keyboard on wlroots/Hyprland. |
| Settings | A normal gpui window. `~/.config/where-gemma/config.toml`, written atomically by the window and applied in-process. Hand edits are read only at start. | `toml@1` + `serde` (already compiled) | No file watcher needed; the settings window is the only writer in practice. |

---

## 1. Battery state

### UPower (system bus, `org.freedesktop.UPower`), live values

| Object / interface | Property | Type | Use |
|---|---|---|---|
| `/org/freedesktop/UPower`, `org.freedesktop.UPower` | `OnBattery` | `b` | the AC/battery input |
| `/org/freedesktop/UPower/devices/DisplayDevice`, `org.freedesktop.UPower.Device` | `Percentage` | `d` | 0–100, the composite battery |
| same | `IsPresent` | `b` | false on desktops: treat as AC |
| same | `State` | `u` | 1 charging, 2 discharging, 4 fully charged |
| same | `WarningLevel` | `u` | 1 none, 3 low, 4 critical. "Low" means ≤ `PercentageLow=20.0` in `/etc/UPower/UPower.conf` (live) |
| same | `PowerSupply` | `b` | true for the laptop battery |

All of them are flagged `emits-change`. Changes arrive as
`org.freedesktop.DBus.Properties.PropertiesChanged(sa{sv}as)` on each object path. A zbus proxy
with property caching (the default) does `GetAll` once, then listens to that signal. No polling.
`Percentage` changes only arrive when UPower re-reads the battery, so expect about one signal per
percent; `TimeToEmpty` also changes on that object and wakes the stream a little more often.
That is cheap.

The DisplayDevice is the right object: it merges multiple batteries and ignores peripherals. The
machine also has `macsmc-ac`, `macsmc-battery` and three `tps6598x` USB-PD supplies in
`/sys/class/power_supply` (live). UPower folds them into `OnBattery`.

### Crate: zbus 5 (already compiled)

The `#[zbus::proxy]` macro needs no introspection data. That matters here: **tuned-ppd's
introspection XML lists no properties** at all, but `GetAll` returns them and tuned-ppd does emit
`PropertiesChanged` for `ActiveProfile` (live, plus `tuned/ppd/controller.py:265`).

```rust
// Cargo.toml: zbus = { version = "5", default-features = false, features = ["async-io"] }
#[zbus::proxy(interface = "org.freedesktop.UPower",
              default_service = "org.freedesktop.UPower", default_path = "/org/freedesktop/UPower")]
trait UPower { #[zbus(property)] fn on_battery(&self) -> zbus::Result<bool>; }

#[zbus::proxy(interface = "org.freedesktop.UPower.Device", default_service = "org.freedesktop.UPower",
              default_path = "/org/freedesktop/UPower/devices/DisplayDevice")]
trait Battery {
    #[zbus(property)] fn percentage(&self) -> zbus::Result<f64>;
    #[zbus(property)] fn is_present(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(interface = "org.freedesktop.UPower.PowerProfiles",
              default_service = "org.freedesktop.UPower.PowerProfiles",
              default_path = "/org/freedesktop/UPower/PowerProfiles")]
trait PowerProfiles { #[zbus(property)] fn active_profile(&self) -> zbus::Result<String>; }

async fn watch_power(tx: async_channel::Sender<Power>) -> zbus::Result<()> {
    let c = zbus::Connection::system().await?;
    let (up, bat) = (UPowerProxy::new(&c).await?, BatteryProxy::new(&c).await?);
    let pp = PowerProfilesProxy::new(&c).await.ok(); // daemon may be absent
    let mut changes = futures_util::stream::select_all([
        up.receive_on_battery_changed().await.map(|_| ()).boxed(),
        bat.receive_percentage_changed().await.map(|_| ()).boxed(),
        // + pp.receive_active_profile_changed() when Some
    ]);
    loop {
        let on_battery = up.on_battery().await? && bat.is_present().await.unwrap_or(false);
        let _ = tx.send(Power { on_battery, percent: bat.percentage().await?, saver: /* pp */ false }).await;
        if changes.next().await.is_none() { break Ok(()) }
    }
}
```

Run it with `cx.background_executor().spawn(...)`, or on the ksni executor thread. zbus with
`async-io` drives its own I/O, so the executor does not matter. If the system bus or UPower is
missing, log once and assume AC: search keeps working and indexing runs at full speed, which is
right for a desktop.

Smaller options: `dbus` (libdbus) would add a C dependency, and gpui already ships zbus, so zbus
is the smallest choice.

### power-profiles-daemon on this machine

- `power-profiles-daemon` is **not installed**. **tuned-ppd 2.28** owns both
  `org.freedesktop.UPower.PowerProfiles` and `net.hadess.PowerProfiles` (live, `busctl status`).
  Profiles are `power-saver`, `balanced` and `performance`. `ActiveProfile` is currently `balanced`.
- `/etc/tuned/ppd.conf` has `battery_detection=true` and `[battery] balanced=balanced-battery`.
  tuned switches its own tuning on battery, but **`ActiveProfile` still reads `balanced`**. So
  `power-saver` means the user chose it on purpose, which is a clean "back off" signal.
- gpui already monitors this service. `gpui-pre-linux/src/linux/power.rs` subscribes to it and
  exposes `cx.power_mode() == PowerMode::LowPower` (**src**). There is no observer callback, only
  a value to read, so it can't wake the indexer. Use our own proxy above; it is three lines.
- Session-bus alternative: the portal property
  `org.freedesktop.portal.PowerProfileMonitor.power-saver-enabled` (v1, live, `false`).

### How KDE PowerDevil relates

PowerDevil (`org.kde.Solid.PowerManagement` on the **session** bus, powerdevil 6.8.3) reads UPower
and power-profiles itself. It offers `currentProfile()` (`"AC"`/`"Battery"`/`"LowBattery"`) and the
signals `profileChanged(s)` and `batteryRemainingTimeChanged(t)`. It also provides
`org.freedesktop.PowerManagement` with `GetPowerSaveStatus()` and `PowerSaveStatusChanged(b)`,
which is **what Baloo listens to** (`baloo/src/file/powerstatemonitor.cpp`). Both are KDE-only,
and the user also runs a Hyprland session (`hyprland-session.target`, waybar), so **use UPower
directly**. Don't take power-saver holds (`HoldProfile`): we are not a game.

---

## 2. Being a good background citizen

### CPU and I/O priority

- **Per-thread works on Linux.** `setpriority(PRIO_PROCESS, 0, 19)`, `sched_setscheduler(0,
  SCHED_IDLE)` and `ioprio_set(IOPRIO_WHO_PROCESS, 0, …)` all act on the *calling thread* when the
  pid is 0. Call them first thing in the `indexer` thread. `pdftotext`, `pdftoppm` and `ffmpeg`
  spawned from that thread inherit nice and the scheduling policy through fork. `libc 0.2.191` is
  already in the lockfile.
  ```rust
  // in indexer::start's thread closure, before run()
  unsafe {
      libc::setpriority(libc::PRIO_PROCESS, 0, 19);
      let p = libc::sched_param { sched_priority: 0 };
      libc::sched_setscheduler(0, libc::SCHED_IDLE, &p);
  }
  ```
- **Don't apply this to the `embedder` thread.** It serves search and indexing from one queue.
  Most of the cost is GPU time, which CPU priority does not touch anyway.
- **Limit:** SCHED_IDLE and nice only rank threads *inside their cgroup*. Under systemd, every app
  has its own cgroup (here `app.slice` weight 100, `background.slice` 30, `session.slice` 500,
  live), so other apps still see our process at normal weight. The only way to make the whole
  process yield system-wide is `CPUWeight=idle` (systemd 259 supports it) or Baloo's `CPUWeight=1`.
  Either would starve the launcher's UI thread under load. Leave the unit's weight alone. Indexing
  is GPU-bound, the machine has 18 cores, and the battery policy below is the lever that matters.
- **ioprio and `IOWeight=` do nothing here.** Every NVMe namespace uses the `[none]` scheduler
  (live). I/O priority classes need BFQ, and cgroup `io.weight` needs BFQ or io.cost. Skip both.
  Baloo still calls `ioprio_set(IOPRIO_CLASS_IDLE)` (`src/file/priority.cpp`); on this disk it is
  a no-op.
- `systemd-run --user --scope --slice=background.slice -p CPUWeight=idle -- ffmpeg …` is the right
  tool for the **heavy media subprocesses** once lily embeds media. It moves just that child into
  a background cgroup. It costs a D-Bus round trip per spawn (a few ms, **unverified**), which is
  fine for minute-long ffmpeg jobs and wasteful for `pdftotext`. Media is deferred to AC anyway,
  so add it only if ffmpeg is noticeable.

### Wakeups

Measured on the running dev instance (`./target/release/where-gemma find …`, pid 1697723) over
20 s, by reading `voluntary_ctxt_switches` per thread:

| Thread | Wakeups / 20 s | Likely cause |
|---|---|---|
| main (`where-gemma`) | 65 | the launcher was probably **open**: the 1 s status `_ticker` plus the input caret blink |
| `Timer` (gpui dispatcher, calloop) | 46 | timers scheduled by the above |
| `blocking-1`, `blocking-2` | 41 each | the `blocking` pool (smol/async-fs/zbus). **Source not identified.** |
| `indexer` | 24 | inotify events (see `OPEN` below) |
| `agx-bo-cache` | 20 | Mesa buffer-object cache reaper, ~1 Hz |

What the code does when no window is open (**src**):

- gpui on Wayland draws only on `wl_surface.frame` callbacks for live windows. The 16.7 ms
  `FRAME_RETRY_INTERVAL` timer runs only for a window whose frame was throttled. The `Timer`
  thread sleeps in `epoll_wait` until something schedules a timer. With no window, gpui keeps no
  frame loop of its own.
- The launcher's `_ticker` (1 Hz) lives in the `Launcher` entity and stops when the window
  closes. Fine.
- `gpui-pre-linux` keeps a power-profile listener on the system bus. It is signal-driven.
- **Our own idle wakeup sources:**
  1. `indexer::wait_while_paused` sleeps 500 ms in a loop while paused: 2 Hz forever. Replace it
     with a `Condvar` or a blocking channel recv on a state change.
  2. **notify 8.2.2 watches with `IN_OPEN`** (`notify/src/inotify.rs:427`, **src**). Every time
     *any* app opens *any* file under ~/Documents and the other roots, we get an
     `Access(Open)` event. The indexer wakes, waits out the 1.5 s debounce, then stats the file
     and queries SQLite. Our own extraction, and our preview thumbnails, re-trigger it too. Fix:
     drop `EventKind::Access(_)` before adding paths. The kernel still delivers the event; only
     notify 9's `Config::with_event_kinds` might change the mask (**unverified**; notify 9 needs
     Rust 1.91).
  3. The embedder's `recv_timeout(180 s)` is one wakeup per 3 minutes. Negligible.
- **To do:** re-measure with the launcher closed and the model unloaded. Use the
  `/proc/<pid>/task/*/status` ctxt-switch diff, or `perf trace -s -p <pid> -- sleep 30`. That will
  show whether `blocking-*` and `agx-bo-cache` keep waking with no window and no model loaded. The
  wgpu/Vulkan device that gpui keeps for rendering may own the `agx-bo-cache` thread.

### Batching GPU work

- Apple GPUs are power-managed by firmware. `/sys/class/drm/card0/device/power/runtime_status` is
  `unsupported` for the `aurora` driver (live), so Linux has no runtime-PM knob to wait on. The
  lever is fewer, larger submissions with long idle gaps between them.
- Today `index_file` calls `embedder.embed_parts` **once per file**, so many small text files mean
  many small GPU passes. On battery: collect pieces across files until 64 inputs or ~4096 tokens
  (`MAX_BATCH` / `MAX_PACK_TOKENS` in `embed.rs`), then embed once. Also stretch the debounce from
  1.5 s to about 30–60 s, so a burst of saves costs one model load and one GPU burst. The
  model then unloads 180 s later, as it does now.
- Search always runs at once and loads the model if needed. That is correct: the user is waiting.

### What Baloo does (KF6, `src/file/`)

- Process: `nice 19`, `SCHED_IDLE`, `ioprio IDLE` (falling back to BE 7). The unit sets
  `Slice=background.slice`, `CPUWeight=1`, `IOWeight=1` and `MemoryHigh=25%` (live,
  `/usr/lib/systemd/user/kde-baloo.service`).
- **On battery** (`fileindexscheduler.cpp`): new, modified and xattr-changed files are still
  indexed (file names and metadata). **Content indexing, the index cleaner and the
  unindexed-file check stop** (`LowPowerIdle` state). A running content-indexing pass is stopped
  when power goes to battery.
- **Idle:** `baloo_idle_monitor` (KIdleTime) switches content extraction between `Slow` and
  `Fast` speed. The thread pool size is 1. Batches halve on failure.
- **Copy:** "on battery: only the cheap, user-visible changes; no backlog, no housekeeping", plus
  one indexing thread. That is the product decision as written. Skip idle-speed switching for v1:
  KIdleTime on Wayland goes through `ext-idle-notify`, which gpui doesn't expose.

---

## 3. inotify at scale

### Limits on this system (live)

| sysctl | Value | Source |
|---|---|---|
| `fs.inotify.max_user_watches` | 540,480 | the kernel's auto-scaled default (~1% of 60 GB RAM). No sysctl.d override. |
| `fs.inotify.max_user_instances` | 256 | `kde-inotify-survey` wrote it (the kernel default is 128) |
| `fs.inotify.max_queued_events` | 16,384 | default |

Usage now: where-gemma 180 watches, baloo_file 177, the whole user 2,971. One watch per
directory, so the limit is far away for XDG folders. It matters only if someone adds `~` or a
huge tree.

### What happens at the limit (notify 8.2.2, **src**)

- `inotify_add_watch` returns `ENOSPC`. notify maps it to `ErrorKind::MaxFilesWatch`.
- On `watcher.watch(root, Recursive)`, the WalkDir loop stops at the first failure and returns
  the error. **The subtrees after that point are silently unwatched.** Our code logs "can't watch"
  and carries on.
- For directories created later, notify sends the error to the event handler once
  (`Err(MaxFilesWatch)`) and stops adding watches.
- **Queue overflow** (`IN_Q_OVERFLOW`, more than 16k pending events, e.g. untarring a big archive)
  arrives as `EventKind::Other` with `Flag::Rescan` and no paths. Today `run()` **drops it**,
  because it only collects `ev.paths`.
- Recursive watches also cover directories we skip (`.git`, `node_modules`, `target`): notify's
  WalkDir does not know `extract::skip_dir`. That costs watches and events, though it is harmless
  at these numbers.

### Fallback: fanotify is out (needs `CAP_SYS_ADMIN`), so rescan

1. On `need_rescan()`, or any `Err(MaxFilesWatch)`, set `rescan = true`. When the power state
   allows, run the existing reconcile walk: `walk` plus a stamp compare, which is already the
   initial scan. It is correct by construction because it compares `(mtime, size, mods)`.
2. If the watch limit was hit, run that walk on a slow timer (hourly on AC, never on battery), and
   show "Some folders aren't watched live" in the tray tooltip and the settings window.
3. Only if this ever happens: replace `RecursiveMode::Recursive` with our own walk that adds
   `NonRecursive` watches and respects `skip_dir`. Not worth writing for v1.

### Editor save patterns, and what the current debounce already handles

| Writer | Pattern | Outcome with today's code |
|---|---|---|
| Kate/KWrite (QSaveFile) | write `name.XXXXXX`, rename over `name` | temp has an unknown extension, so it isn't `indexable`. The rename event carries `name`, which is reindexed. |
| vim (default `backupcopy=auto`) | probe file `4913`, `name~` backup, write `name` | `4913` and `name~` aren't indexable. Swap files `.name.swp` are hidden, so skipped. |
| gedit / GTK `g_file_replace` | `.goutputstream-XXXXXX`, then rename | hidden, so skipped |
| LibreOffice | `.~lock.name#`, `luXXXX.tmp`, then rename | lock file hidden; `.tmp` not indexable |
| Browsers | `x.part` / `x.crdownload`, then rename | not indexable until renamed |
| `cp` of a large file | a stream of `MODIFY` | 1.5 s of quiet can fire mid-copy. The next event or the next walk fixes it (the stamp differs). |

Paths that no longer exist go to `store.remove`, which is a no-op for temp files we never stored.
So the 1.5 s collect-then-dedupe debounce already copes. Add only: (a) drop `Access` events, (b)
honor `Rescan`, (c) a longer window on battery. No `notify-debouncer-*` crate is needed.

---

## 4. Tray on Plasma 6.8 Wayland

### Protocol (live)

`org.kde.StatusNotifierWatcher` at `/StatusNotifierWatcher` on the session bus, with
`IsStatusNotifierHostRegistered = true`, `ProtocolVersion = 0`, four items registered.
`org.kde.xembedsniproxy` and `org.kde.gmenudbusmenuproxy` are running too. Hyprland's waybar
also hosts SNI (it is in `~/.config/autostart`).

### ksni 0.3.8 (released 2026-11-25)

- **D-Bus stack:** `zbus ^5`, `default-features = false`, the same zbus as gpui. Its default
  feature is `tokio`. **Use `default-features = false, features = ["async-io"]`**, which runs its
  own `async-executor` driver thread (`compat.rs`, **src**) and pulls no tokio. The `blocking`
  feature is a thin wrapper that still needs one of the two runtimes.
- **API:** `impl ksni::Tray`, then `tray.spawn().await` → `Handle<T>`, then
  `handle.update(|t| …).await`. Trait methods: `id`, `title`, `icon_name`, `icon_pixmap`,
  `overlay_icon_name`, `attention_icon_name`, `status` (`Passive`/`Active`/`NeedsAttention`),
  `tool_tip` (`ToolTip { title, description, icon_name, icon_pixmap }`), `menu`, `activate`,
  `secondary_activate`, `menu_about_to_show` (0.3.6).
- **0.3.7** added `ksni::current_xdg_activation_token()`, the activation token of the click being
  handled. We need it to raise the settings window on Wayland (see §8).

```rust
// ksni = { version = "0.3.8", default-features = false, features = ["async-io"] }
struct Tray { tx: async_channel::Sender<Cmd>, done: usize, total: usize, paused: bool, mode: &'static str }
impl ksni::Tray for Tray {
    fn id(&self) -> String { "where-gemma".into() }
    fn title(&self) -> String { "where-gemma".into() }
    fn icon_name(&self) -> String { APP_ID.into() }            // installed hicolor icon
    fn overlay_icon_name(&self) -> String { if self.paused { "media-playback-pause".into() } else { String::new() } }
    fn status(&self) -> ksni::Status { if self.total > self.done || self.paused { ksni::Status::Active } else { ksni::Status::Passive } }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "where-gemma".into(),
                        description: format!("{}/{} files · {}", self.done, self.total, self.mode), ..Default::default() }
    }
    fn activate(&mut self, _x: i32, _y: i32) { let _ = self.tx.try_send(Cmd::Toggle); }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem { label: "Search…".into(), activate: Box::new(|t: &mut Self| { let _ = t.tx.try_send(Cmd::Toggle); }), ..Default::default() }.into(),
            CheckmarkItem { label: "Pause indexing".into(), checked: self.paused,
                            activate: Box::new(|t: &mut Self| { let _ = t.tx.try_send(Cmd::SetPaused(!t.paused)); }), ..Default::default() }.into(),
            StandardItem { label: "Settings…".into(),
                           activate: Box::new(|t: &mut Self| { let _ = t.tx.try_send(Cmd::Settings(ksni::current_xdg_activation_token())); }), ..Default::default() }.into(),
            MenuItem::Separator,
            StandardItem { label: "Quit".into(), activate: Box::new(|t: &mut Self| { let _ = t.tx.try_send(Cmd::Quit); }), ..Default::default() }.into(),
        ]
    }
}
```

`Cmd` flows over the `async_channel` that `gui()` already uses for socket requests: one receive
loop in the gpui app.

### Gotchas

- **`Status::Passive` puts the item in Plasma's hidden "show more" area.** Use it when idle, so
  the icon appears only while there is something to show (indexing, paused, error), as KDE Connect
  and Discover do. If the user wants it always visible, Plasma's tray settings can pin it.
- **Throttle updates.** Each `handle.update` that changes the tooltip emits `NewToolTip`, and
  plasmashell wakes up. Push progress at most every ~5 s and on state changes, not per file.
- Overlay icons: Plasma's SNI host paints `OverlayIconName` over the icon (**unverified on
  6.8**: check it once). Fallback: install a second icon, `<APP_ID>-paused`, and swap
  `icon_name`.
- `NeedsAttention` + `attention_icon_name` for "model file missing" or "watch limit hit".
- If no SNI host is present (GNOME without the extension), `spawn()` still succeeds and waits for
  the watcher. Nothing breaks.
- Not done: progress through `org.kde.JobViewServer` (Plasma's job notifications). It is KDE-only
  and the tooltip is enough.

---

## 5. Global shortcut

### Portal (live)

`org.freedesktop.portal.GlobalShortcuts` **version 2** on `org.freedesktop.portal.Desktop`,
backed by `xdg-desktop-portal-kde 6.8.3` (`kde-portals.conf: default=kde`), with
xdg-desktop-portal 1.22.1. Methods: `CreateSession`, `BindShortcuts`, `ListShortcuts`,
`ConfigureShortcuts` (v2). Signals: `Activated(o,s,t,a{sv})`, `Deactivated`, `ShortcutsChanged`.
`org.freedesktop.host.portal.Registry` v1 is present.

### How binding works on KDE (`xdg-desktop-portal-kde/src/globalshortcuts.cpp`, **src**)

1. `CreateSession` loads the actions kglobalaccel already stores for this app's component.
2. `BindShortcuts` compares the requested ids with the stored ones. **The dialog appears only for
   new ids.** The user sees "where-gemma wants to register shortcuts" with `preferred_trigger`
   pre-filled, and can change or reject it. Ids we bound before go through silently. If the user
   rejects, the new ids get no keys, but `preferred_trigger` is still saved as the *default*.
3. Shortcuts live in kglobalaccel (`~/.config/kglobalshortcutsrc`), so **they survive restarts and
   relogins**. They fire only while our process holds a session, which is fine for a resident
   daemon.
4. `ConfigureShortcuts` opens `systemsettings://kcm_keys/<component>`. That is the settings
   window's "Change shortcut…" button.
5. `Activated` carries an `activation_token` in its options. We don't need it for a layer
   surface: KWin activates top/overlay layer surfaces that accept focus on map
   (`layershellv1window.cpp:320`).

### Requirements and gotchas

- **Host apps must register an app id first**: `org.freedesktop.host.portal.Registry.Register`.
  The id must match an installed `<app_id>.desktop` (`xdp-app-info.c`: `REQUIRE_GAPPINFO`, **src**).
  Registration must happen **before any other portal call on that D-Bus connection**.
- **ashpd rejects ids without a dot** (`is_valid_app_id`: at least 2 segments, `-` only in the
  last one). So `where-gemma` is invalid. Pick a reverse-DNS id, e.g.
  `io.github.OWNER.WhereGemma` (placeholder), and use it everywhere: window `app_id`,
  `<APP_ID>.desktop`, the icon name, and the portal. The layer-shell `namespace` can stay
  `where-gemma`.
- **gpui already makes portal calls through the same ashpd** (Settings, OpenURI, FileChooser), on
  ashpd's shared session connection. If we call `register_host_app` on that connection after
  gpui's first call, it fails. **Use a dedicated connection** (**unverified at runtime**, inferred
  from the spec and the ashpd source):

```rust
// ashpd = { version = "0.13", default-features = false, features = ["async-io", "global_shortcuts"] }
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
let conn = zbus::Connection::session().await?;           // fresh: no portal calls on it yet
ashpd::register_host_app_with_connection(conn.clone(), APP_ID.try_into()?).await?;
let gs = GlobalShortcuts::with_connection(conn).await?;
let session = gs.create_session(Default::default()).await?;
let toggle = NewShortcut::new("toggle", "Open where-gemma").preferred_trigger("CTRL+SHIFT+space");
gs.bind_shortcuts(&session, &[toggle], None, Default::default()).await?.response()?;
let mut hits = gs.receive_activated().await?;
while let Some(a) = hits.next().await {
    if a.shortcut_id() == "toggle" { tx.send(Cmd::Toggle).await?; }
}
```

### Comparison

| | Portal (ashpd) | KDE custom shortcut → `where-gemma` (today) | KGlobalAccel D-Bus direct |
|---|---|---|---|
| Setup | one dialog on first run | manual steps in System Settings | none |
| Survives restart | yes (kglobalaccel) | yes | yes |
| Works when the app isn't running | **no** | yes (it launches the app) | no |
| Hyprland | yes (xdph implements it) | no | no |
| Latency | a D-Bus signal to the resident process | fork + exec of a CLI + socket write | a D-Bus signal |
| Code | ~20 lines | 0 | ~40 lines, private API (`doRegister`, `setShortcutKeys`, `globalShortcutPressed` on `/component/<name>`) |

**Recommend the portal, and keep the socket path.** `where-gemma` and `where-gemma find Q` stay
useful for scripts and as a fallback when the daemon isn't running. Live note: there is **no**
where-gemma entry in `~/.config/kglobalshortcutsrc` today. Also, the README's "Command:
`where-gemma`" assumes `~/.local/bin` is on PATH, but the systemd user manager's PATH is
`/usr/local/bin:/usr/bin:/bin` (live). Use the absolute path. Skip KGlobalAccel direct: the
portal is the supported wrapper around it.

---

## 6. Autostart for a cloned-repo install

### Recommendation: systemd user service

Plasma 6 starts through systemd: `plasma-workspace.target` → `graphical-session.target`. XDG
autostart files already run as transient `app-*@autostart.service` units through
`systemd-xdg-autostart-generator` (e.g. `app-waybar@autostart.service`, live). An autostart
`.desktop` file would give us journald logs too, but **no restart on crash and no ordering**. A
real unit gets both, plus resource controls if we ever need them. `WAYLAND_DISPLAY=wayland-1`,
`XDG_CURRENT_DESKTOP=KDE` and `DISPLAY=:0` are already in `systemctl --user show-environment`
(live). Hyprland needs `dbus-update-activation-environment --systemd` or uwsm to do the same;
this machine has a `hyprland-session.target`.

`data/where-gemma.service` (modeled on `/usr/lib/systemd/user/kde-baloo.service`):

```ini
[Unit]
Description=where-gemma semantic file search
PartOf=graphical-session.target
After=graphical-session.target
StartLimitIntervalSec=120
StartLimitBurst=3

[Service]
ExecStart=%h/.local/bin/where-gemma daemon
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
```

- `daemon` is **a new subcommand we need**. Today a bare `where-gemma` starts the instance *and*
  opens the launcher. The service must start resident with no window (the indexer, tray and
  shortcut only).
- Raise `StartLimitIntervalSec`. With the defaults (5 starts per 10 s), `RestartSec=5` never trips
  the limit, so a permanent error like "no model at …" would restart forever. Better: don't exit
  on a missing model. Stay up, show `NeedsAttention` in the tray, and keep the socket.
- No `Slice=background.slice`, `CPUWeight` or `IOWeight`: see §2. The process hosts the UI.
- `PartOf` stops it at logout. stderr goes to journald (`journalctl --user -u where-gemma`).
- Not done: socket activation (`where-gemma.socket`). The indexer has to run from login anyway.

### `make install` (`just` isn't on the host; `make` is)

```make
APP_ID ?= io.github.OWNER.WhereGemma
PREFIX ?= $(HOME)/.local
build:
	toolbox run -c gpui-kit-build bash -lc 'GLSLC=/run/host/usr/bin/glslc cargo build --release'
install:
	install -Dm755 target/release/where-gemma $(PREFIX)/bin/where-gemma
	sed 's|@BIN@|$(PREFIX)/bin/where-gemma|; s|@APP_ID@|$(APP_ID)|' data/where-gemma.desktop.in \
	  > $(PREFIX)/share/applications/$(APP_ID).desktop
	install -Dm644 data/where-gemma.svg $(PREFIX)/share/icons/hicolor/scalable/apps/$(APP_ID).svg
	install -Dm644 data/where-gemma.service $(HOME)/.config/systemd/user/where-gemma.service
	systemctl --user daemon-reload
	systemctl --user enable --now where-gemma.service
uninstall:
	-systemctl --user disable --now where-gemma.service
	rm -f $(PREFIX)/bin/where-gemma $(PREFIX)/share/applications/$(APP_ID).desktop \
	  $(PREFIX)/share/icons/hicolor/scalable/apps/$(APP_ID).svg $(HOME)/.config/systemd/user/where-gemma.service
```

`data/where-gemma.desktop.in`:

```ini
[Desktop Entry]
Type=Application
Name=where-gemma
Comment=Find files by describing them
Exec=@BIN@
Icon=@APP_ID@
Categories=Utility;
Keywords=search;find;files;semantic;
StartupNotify=false
```

- The `.desktop` file does three jobs: a menu entry (launching it toggles through the socket), the
  portal app-id match, and KWin's icon lookup for the settings window (window `app_id` = `APP_ID`).
- `make install` runs on the host and `make build` in the toolbox. Aurora's `/usr` is read-only, so
  everything goes in `~/.local` and `~/.config`. KDE's sycoca picks up new `.desktop` files by
  itself; `kbuildsycoca6` forces it.
- The model GGUF stays a manual step (README).

---

## 7. Layer-shell launcher on KWin

### Keyboard interactivity: use `OnDemand`

- KWin stores `keyboard_interactivity` as a single bool: `pending->acceptsFocus =
  keyboard_interactivity;` (`src/wayland/layershell_v1.cpp:246`, KWin master, **src**). **Exclusive
  and OnDemand behave the same on KWin.** The surface gets activated when mapped (top/overlay
  layers), and clicking another window takes keyboard focus away. So "Exclusive" isn't keeping
  focus on KWin today; it just doesn't close.
- On wlroots compositors and Hyprland, Exclusive really grabs the keyboard until the surface
  unmaps. That is wrong for a launcher that should close on click-away.
- **Recommend `KeyboardInteractivity::OnDemand`, and close when the window deactivates.** gpui
  flips window activation on `wl_keyboard.enter/leave` (`wayland/client.rs:2097–2106`), so
  `cx.observe_window_activation(window, |_, w, cx| if !w.is_window_active() { close(w, cx) })`
  works for layer surfaces too.
- **Conflict: drag-and-drop to search by example.** To drag from Dolphin you click Dolphin first,
  which blurs the launcher, and close-on-blur kills the drop target. Options: (a) open the launcher
  with the shortcut *during* the drag (**untested** whether kglobalaccel fires mid-drag on KWin);
  (b) don't close on blur while a drop has hovered recently; (c) a setting. Test (a) before
  writing any code.

### Which output

- gpui passes `WindowOptions.display_id` → `wl_output` for layer surfaces, and `None` → null
  output. **KWin then uses `workspace()->activeOutput()`** (`layershellv1integration.cpp`,
  **src**). That is the output with the active window, or the one under the cursor if "active
  screen follows mouse" is on. KRunner behaves the same.
- **Bug-in-waiting:** `open()` computes the top margin from `cx.primary_display()` height × 0.2.
  With two monitors of different heights, the margin is wrong on the non-primary one. Fix: a
  fixed margin, or 20% of the smallest display. We can't know which output KWin picks before the
  surface is configured.

### KRunner conventions worth matching

KRunner on Plasma 6 is a plasma-shell surface, not a layer surface, but its behavior is the
reference. It sits top-centered (or free-floating) on the active screen, closes on focus loss
unless pinned, closes on Esc, has history, and optionally keeps the previous query. We already
have top-center, Esc and the toggle. Add close-on-blur. Optional: keep the last query when
reopening within a few seconds.

### Detecting missing layer-shell

`gpui_kit::open_window` with `WindowKind::LayerShell` returns `LayerShellNotSupportedError` when
the `zwlr_layer_shell_v1` global is missing (`gpui-pre-linux/src/linux/wayland/window.rs:166`).
`launcher::open` already falls back to `WindowKind::Normal` on any error. Only improvement: log
"no layer-shell: using a normal window" once, by downcasting the error, so real failures aren't
hidden. KWin 6.8 and Hyprland have layer-shell; GNOME/Mutter doesn't.

---

## 8. Settings window and config file

### Window

- A second `gpui_kit::open_window` with `WindowKind::Normal`, `app_id: Some(APP_ID)`, a
  titlebar, and resizable. It is an xdg-toplevel, so KWin gives it decorations (or the kit's
  client-side frame), a taskbar entry, and the `.desktop` icon through the app id. Keep a single
  instance: store its handle in a global, as `OpenLauncher` does, and focus it if it's already
  open.
- Contents: status (files, passages, mode, "paused because battery is 18%"), pause/resume, the
  folder list (add/remove, through ashpd's FileChooser, already compiled), exclusions, the
  shortcut (show the `trigger_description` from `ListShortcuts`, and a "Change…" button that calls
  `ConfigureShortcuts`), the model path, and battery thresholds.
- **Focus on Wayland:** opened from a tray click, the window has no activation token, so KWin's
  focus-stealing prevention may map it behind the active window or with "demands attention"
  (**unverified**). ksni 0.3.7 gives us the token (`current_xdg_activation_token()`), but **gpui
  only consumes a token at startup** (`take_startup_activation_token_from_environment`). There is
  no public per-window token API (**src**). Try it first. If it doesn't focus, that is a small
  gpui-kit patch (call `xdg_activation_v1.activate(token, surface)` after mapping).

### Config: `~/.config/where-gemma/config.toml`

```toml
folders = ["~/Documents", "~/Downloads", "~/Desktop", "~/Pictures", "~/Music", "~/Videos"]
exclude = ["node_modules", "target", "*.iso"]       # dir names or globs, on top of the built-in skips
model = "~/.local/share/where-gemma/embeddinggemma-2-BF16.gguf"

[battery]
heavy_above = 80      # % on battery at or above which heavy work runs
pause_below = 20      # % on battery at or below which indexing pauses
power_saver_is_battery = true
```

- `toml 1.2` and `serde` are already compiled. On first run, migrate the existing
  `~/.config/where-gemma/folders` file (read it and write `folders = [...]`), or keep reading it as
  a fallback.
- `WHERE_GEMMA_MODEL` keeps overriding `model`.
- Write it atomically: write `config.toml.tmp`, then rename. Respect `$XDG_CONFIG_HOME`
  (`indexer::roots` already does).
- **No live reload of hand edits.** The settings window applies each change in-process, then
  writes the file. Hand edits apply at the next start (`systemctl --user restart where-gemma`).
  Folder and exclusion changes need the indexer to restart with new roots: send a `Reload`
  message, drop the watcher, and rerun `run()`. The reconcile walk makes this correct.
- Not stored: the shortcut (kglobalaccel owns it) and the pause toggle (runtime only, cleared on
  restart, so a forgotten pause doesn't silently stop indexing for good).

---

## Battery policy state machine

### Inputs

| Input | Source |
|---|---|
| `ac` | `!OnBattery \|\| !DisplayDevice.IsPresent`, or UPower unavailable (assume AC) |
| `pct` | `DisplayDevice.Percentage` |
| `saver` | `PowerProfiles.ActiveProfile == "power-saver"` (with `power_saver_is_battery`) |
| `user_pause` | tray / settings toggle |
| `rescan` | internal flag: startup, Rescan overflow, watch-limit hit, folders changed, heavy work skipped |

### States

```
                 user_pause                        user_pause off
   any state ───────────────▶ UserPaused ───────────────────────▶ (re-evaluate)

   Full   ── on battery & pct < heavy_above-2,  or saver ──▶ Light
   Light  ── ac & !saver,  or (battery & pct ≥ heavy_above & !saver) ──▶ Full
   Light  ── battery & pct ≤ pause_below ──▶ LowPaused
   LowPaused ── ac  ──▶ Full (or Light if saver)
   LowPaused ── battery & pct ≥ pause_below+5  ──▶ Light      (only on a gauge jump)
```

The ±2 / +5 hysteresis absorbs gauge jitter around 80% and 20%. On battery `pct` only goes down,
so in practice you leave LowPaused by plugging in.

| State | Event-driven updates (inotify) | Startup / `rescan` walk | Heavy work (PDF page images, video, audio, files > 1 MB of text) | Embedding cadence | Search |
|---|---|---|---|---|---|
| **Full** | all indexable files | runs now if `rescan` | yes | 1.5 s debounce, per file as today | ✓ |
| **Light** | **text-only** files (`wanted_mask == Text`) under the size cap. Others are skipped and `rescan = true` is set. | **deferred** (`rescan` stays set) | no | 30–60 s debounce, pieces batched across files up to 64 inputs / 4096 tokens | ✓ |
| **LowPaused** | collect paths in a dirty set (bounded at ~10k, then just `rescan = true`) | no | no | no GPU work | ✓ (query embed only) |
| **UserPaused** | same as LowPaused | no | no | none | ✓ |

### Why no "deferred queue" is needed

A skipped file either stays unrecorded or keeps an old `(mtime, size, mods)` stamp. Entering
**Full** with `rescan = true` runs the existing reconcile walk (`walk` + stamp compare), and that
finds every deferred file, including ones that changed while we were paused. The only new state is
one bool. The dirty set in the paused states just avoids a full walk when only a few files
changed: on resume, handle the dirty set if it didn't overflow, otherwise walk.

### Mechanics

- `Progress` gains `mode: AtomicU8` (Full/Light/LowPaused/UserPaused) and `rescan: AtomicBool`.
  The power watcher writes `mode`. The indexer reads it before each file and each batch.
- Replace `wait_while_paused` (500 ms poll) with a `Condvar` or a channel the power watcher
  signals. No timer runs while paused.
- The tray tooltip shows the mode and its reason: "Light: on battery (64%)", "Paused: battery
  18%", "Paused by you".

---

## Uncertainties and things not verified live

- **Idle wakeups with the launcher closed** were not measured. The running instance most likely had
  its window open. The `blocking-*` (2 Hz) and `agx-bo-cache` (1 Hz) wakeups are unexplained until
  someone re-measures with the window closed and the model unloaded.
- **Portal registration on a dedicated connection** is inferred from the spec ("before any portal
  call") and the ashpd source. It hasn't been run. Also unverified: whether KDE's portal
  overwrites a user-customized key on rebind (`setShortcut(..., Autoloading)`).
- **Settings-window focus** from a tray click without an activation token is untested. gpui has no
  public API to pass a later token.
- **KWin's Exclusive == OnDemand** is from KWin master source, not the 6.8.2 tag. Behavior seen in
  use (clicking away moves focus) should confirm it.
- **Plasma's rendering of `OverlayIconName`** is untested on 6.8.
- **Whether kglobalaccel shortcuts fire mid-drag** (for drop-to-search with close-on-blur) is
  untested.
- notify 9's `with_event_kinds`: whether it narrows the kernel inotify mask or filters after
  delivery is unknown. Staying on notify 8 plus a filter is the safe choice.
- The `systemd-run --scope` spawn cost and Hyprland's GlobalShortcuts dialog flow were not
  measured.

## Sources

- Live: `kwin_wayland --version` (6.8.2); `busctl`/`gdbus introspect` on UPower, PowerProfiles,
  StatusNotifierWatcher, kglobalaccel, portal Desktop; `/etc/UPower/UPower.conf`;
  `/etc/tuned/ppd.conf`; `/usr/lib/systemd/user/kde-baloo.service`; `/proc/sys/fs/inotify/*`;
  `/sys/block/*/queue/scheduler`; `/proc/<pid>/fdinfo` watch counts; `systemctl --user
  show-environment`; `cargo tree` on this repo.
- UPower D-Bus: https://upower.freedesktop.org/docs/UPower.html,
  https://upower.freedesktop.org/docs/Device.html
- power-profiles-daemon D-Bus:
  https://upower.pages.freedesktop.org/power-profiles-daemon/gdbus-org.freedesktop.UPower.PowerProfiles.html
- Baloo: https://invent.kde.org/frameworks/baloo/-/tree/master/src/file (`powerstatemonitor.cpp`,
  `fileindexscheduler.cpp`, `filecontentindexer.cpp`, `priority.cpp`, `extractor/main.cpp`)
- KWin: https://invent.kde.org/plasma/kwin/-/blob/master/src/wayland/layershell_v1.cpp,
  `src/layershellv1integration.cpp`, `src/layershellv1window.cpp`
- wlr-layer-shell protocol:
  https://wayland.app/protocols/wlr-layer-shell-unstable-v1#zwlr_layer_surface_v1:enum:keyboard_interactivity
- xdg-desktop-portal: https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html,
  https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.host.portal.Registry.html,
  https://github.com/flatpak/xdg-desktop-portal/blob/main/shared/xdp-app-info.c
- xdg-desktop-portal-kde: https://invent.kde.org/plasma/xdg-desktop-portal-kde/-/blob/master/src/globalshortcuts.cpp
- ksni: https://github.com/iovxw/ksni/blob/master/CHANGELOG.md, https://crates.io/crates/ksni (0.3.8)
- ashpd: https://crates.io/crates/ashpd (0.13.13 in tree, 0.14.3 latest on zbus 6); source
  `ashpd-0.13.13/src/{registry.rs,app_id.rs,desktop/global_shortcuts.rs}`
- notify: https://github.com/notify-rs/notify/blob/main/notify/CHANGELOG.md; source
  `notify-8.2.2/src/inotify.rs`
- gpui (gpui-pre 0.3.12): `gpui-pre-linux/src/linux/{power.rs,dispatcher.rs,wayland/client.rs,wayland/window.rs}`,
  `gpui-pre/src/platform/layer_shell.rs`, `gpui-pre/src/app.rs`
- systemd: `systemd.resource-control(5)` (`CPUWeight=idle`, `IOWeight=`), `systemd.unit(5)`
  (`StartLimitIntervalSec=`), `systemd-xdg-autostart-generator(8)`
- Linux: `setpriority(2)` (NPTL: per-thread), `sched(7)` (`SCHED_IDLE`), `ioprio_set(2)`,
  `inotify(7)`

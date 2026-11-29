//! Listening to a recording or video from the matched moment before opening it: `ffplay`, with
//! no window, for as long as the same result stays selected.

use std::io::{ErrorKind, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use gpui_kit::*;

use super::{Key, Launcher};
use crate::index::extract;
use crate::index::store::Hit;
use crate::ui::preview::{self, file_name};

const PLAYER: &str = "ffplay";

/// A player process, killed when this is dropped: by the next toggle, a change of selection or
/// query, or the launcher closing.
struct Playback(Child);

impl Playback {
    /// Call from the main thread only: the kernel kills the player when the thread that
    /// started it ends, which is how it can't outlive the app however the app dies.
    fn start(mut command: Command) -> std::io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: prctl and getppid are async-signal-safe and touch no memory of ours.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The app went before the request above could take.
                if libc::getppid() != parent {
                    return Err(ErrorKind::Interrupted.into());
                }
                Ok(())
            });
        }
        command.spawn().map(Self)
    }
}

impl Playback {
    /// `None` while it runs; then whether it played. `ffplay` exits 0 even when it couldn't,
    /// so a complaint counts too: at its quietest it makes at most a line, never enough to
    /// fill the pipe while it plays.
    fn finished(&mut self) -> Option<bool> {
        let status = match self.0.try_wait() {
            Ok(None) => return None,
            status => status,
        };
        let mut said = Vec::new();
        if let Some(stderr) = &mut self.0.stderr {
            let _ = stderr.read_to_end(&mut said);
        }
        Some(matches!(status, Ok(Some(status)) if status.success()) && said.is_empty())
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn player(path: &Path, from: usize) -> Command {
    let mut command = Command::new(PLAYER);
    // Local files only: a playlist dressed as a recording mustn't reach the network.
    command
        .args(["-nodisp", "-autoexit", "-vn", "-sn"])
        .args(["-nostats", "-hide_banner", "-loglevel", "fatal"])
        .args(["-protocol_whitelist", "file", "-ss"])
        .arg(from.to_string())
        .arg("-i")
        // Absolute, so a name is never read as a flag or a protocol.
        .arg(std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path)));
    command
}

pub(super) struct Audition {
    playback: Playback,
    /// What is playing.
    pub(super) key: Key,
    /// Watches for the end; dropped, and so stopped, with the rest.
    _watch: Task<()>,
}

/// Where in a recording or video a hit's playback starts, in seconds.
pub(super) fn start_of(hit: &Hit) -> usize {
    extract::parse_mmss(&hit.loc).unwrap_or(0)
}

impl Launcher {
    /// The selected result, if there is something to listen to.
    pub(super) fn audible(&self) -> Option<Hit> {
        if self.palette.is_some() {
            return None;
        }
        self.active_hit(self.selected).filter(|hit| {
            matches!(
                preview::kind(&hit.path),
                preview::Kind::Audio | preview::Kind::Video
            )
        })
    }

    /// Starts or stops the selected result's sound.
    pub(super) fn toggle_audition(&mut self, cx: &mut Context<Self>) {
        let Some(hit) = self.audible() else {
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        cx.notify();
        if self.audition.take().is_some_and(|a| a.key == key) {
            return;
        }
        self.open_error = None;
        if !hit.path.exists() {
            self.open_error = Some(format!("{} is no longer there.", file_name(&hit.path)));
            return;
        }
        let playback = match Playback::start(player(&hit.path, start_of(&hit))) {
            Ok(playback) => playback,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.open_error = Some(format!(
                    "Can't play: {PLAYER} (part of FFmpeg) isn't installed."
                ));
                return;
            }
            Err(e) => {
                self.open_error = Some(format!("Can't start {PLAYER}: {e}."));
                return;
            }
        };
        let _watch = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                if !matches!(this.update(cx, |this, cx| this.audition_runs(cx)), Ok(true)) {
                    break;
                }
            }
        });
        self.audition = Some(Audition {
            playback,
            key,
            _watch,
        });
    }

    /// Notices the player ending by itself.
    fn audition_runs(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(audition) = &mut self.audition else {
            return false;
        };
        let Some(played) = audition.playback.finished() else {
            return true;
        };
        if !played {
            let name = file_name(&audition.key.0);
            self.open_error = Some(format!(
                "No sound from {name}: it may have no audio track, or no output to play on."
            ));
        }
        self.audition = None;
        cx.notify();
        false
    }

    /// Stops the sound once what is playing is no longer what is selected.
    pub(super) fn sync_audition(&mut self) {
        if let Some(audition) = &self.audition {
            let selected = self.audible().map(|hit| (hit.path, hit.loc));
            if selected.as_ref() != Some(&audition.key) {
                self.audition = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::{Playback, player};

    #[test]
    fn the_player_starts_at_the_match_and_dies_with_its_handle() {
        let command = player(Path::new("/m/-rf.mp3"), 75);
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(args[args.len() - 4..], ["-ss", "75", "-i", "/m/-rf.mp3"]);

        let mut sleep = Command::new("sleep");
        sleep.arg("60");
        let playback = Playback::start(sleep).unwrap();
        let pid = playback.0.id();
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        drop(playback);
        // Killed and reaped: not even a zombie is left.
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        // Exit status alone doesn't say whether it played.
        for (script, played) in [("true", true), ("echo no >&2", false), ("false", false)] {
            let mut sh = Command::new("sh");
            sh.args(["-c", script]);
            let mut playback = Playback::start(sh).unwrap();
            let done = loop {
                if let Some(done) = playback.finished() {
                    break done;
                }
                std::thread::yield_now();
            };
            assert_eq!(done, played, "{script}");
        }
        let missing = Playback::start(Command::new("no-such-player-here"));
        assert!(missing.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));
    }
}

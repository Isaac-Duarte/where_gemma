//! Lazy, idle-reaped stdio NDJSON worker and bounded oneshot execution for external plugins.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use where_gemma_plugin::{Action, Item, Request, Response};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Worker,
    Oneshot,
}

struct RunningWorker {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<String>,
    last_used: Instant,
}

impl Drop for RunningWorker {
    fn drop(&mut self) {
        // Close stdin first so well-behaved workers exit on EOF before SIGKILL.
        drop(self.stdin.take());
        for _ in 0..5 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Manages a persistent NDJSON worker child process: lazy-started and idle-reaped.
pub(super) struct Worker {
    argv: Vec<String>,
    dir: PathBuf,
    timeout: Duration,
    inner: Mutex<Option<RunningWorker>>,
    next_id: AtomicU64,
}

impl Worker {
    pub(super) fn new(argv: Vec<String>, dir: PathBuf, timeout: Duration) -> Self {
        Self {
            argv,
            dir,
            timeout,
            inner: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }
    }

    fn spawn(&self) -> Result<RunningWorker> {
        let (program, args) = self.argv.split_first().context("empty plugin exec")?;
        let mut child = Command::new(program)
            .args(args)
            .current_dir(&self.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("spawning plugin {program}"))?;
        let stdin = child.stdin.take().context("missing plugin stdin")?;
        let stdout = child.stdout.take().context("missing plugin stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("plugin-reader".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    match line {
                        Ok(l) if !l.trim().is_empty() => {
                            if tx.send(l).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            })
            .context("spawning plugin reader thread")?;
        Ok(RunningWorker {
            child,
            stdin: Some(stdin),
            rx,
            last_used: Instant::now(),
        })
    }

    fn write_request(running: &mut RunningWorker, req: &Request) -> Result<()> {
        let stdin = running.stdin.as_mut().context("plugin stdin closed")?;
        serde_json::to_writer(&mut *stdin, req)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    fn read_matching(&self, running: &mut RunningWorker, want_id: Option<u64>) -> Result<Response> {
        let deadline = Instant::now() + self.timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("plugin timed out after {} ms", self.timeout.as_millis());
            }
            let line = running
                .rx
                .recv_timeout(left)
                .map_err(|_| anyhow::anyhow!("plugin timed out or exited"))?;
            let resp: Response =
                serde_json::from_str(&line).context("invalid JSON response from plugin")?;
            match (want_id, &resp) {
                (Some(id), Response::Results { id: got, .. }) if *got < id => continue,
                (Some(id), Response::Results { id: got, .. }) if *got == id => return Ok(resp),
                (None, Response::Activated { .. }) => return Ok(resp),
                _ => bail!("unexpected response from plugin"),
            }
        }
    }

    fn round_trip(&self, req: &Request, want_id: Option<u64>) -> Result<Response> {
        let mut guard = self.inner.lock().unwrap();
        if let Some(running) = guard.as_mut()
            && matches!(running.child.try_wait(), Ok(Some(_)) | Err(_))
        {
            *guard = None;
        }
        if guard.is_none() {
            *guard = Some(self.spawn()?);
        }
        let res = (|| {
            let running = guard.as_mut().unwrap();
            Self::write_request(running, req)?;
            let resp = self.read_matching(running, want_id)?;
            running.last_used = Instant::now();
            Ok(resp)
        })();
        if res.is_err() {
            *guard = None;
        }
        res
    }

    pub(super) fn query(&self, query: &str, scoped: bool) -> Result<Vec<Item>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = Request::Query {
            id,
            query: query.to_string(),
            scoped,
        };
        match self.round_trip(&req, Some(id))? {
            Response::Results { items, .. } => Ok(items),
            Response::Activated { .. } => bail!("unexpected activation response to query"),
        }
    }

    pub(super) fn activate(&self, item_id: &str, secondary: bool) -> Result<Option<Action>> {
        let req = Request::Activate {
            id: item_id.to_string(),
            secondary,
        };
        match self.round_trip(&req, None)? {
            Response::Activated { ok, error, action } => {
                if ok {
                    Ok(action)
                } else {
                    bail!("{}", error.unwrap_or_else(|| "plugin failed".into()))
                }
            }
            Response::Results { .. } => bail!("unexpected query response to activation"),
        }
    }

    pub(super) fn reap_if_idle(&self, max_idle: Duration) {
        let Ok(mut guard) = self.inner.try_lock() else {
            return;
        };
        if guard
            .as_ref()
            .is_some_and(|running| running.last_used.elapsed() >= max_idle)
        {
            let stale = guard.take();
            drop(guard);
            drop(stale);
        }
    }

    #[cfg(test)]
    pub(super) fn is_running(&self) -> bool {
        let mut guard = self.inner.lock().unwrap();
        let alive = guard
            .as_mut()
            .is_some_and(|w| matches!(w.child.try_wait(), Ok(None)));
        if !alive {
            *guard = None;
        }
        alive
    }
}

/// Spawns a oneshot plugin process for one request, enforces `timeout`, and never uses a shell.
pub(super) fn run_oneshot(
    argv: &[String],
    dir: &Path,
    req: &Request,
    timeout: Duration,
) -> Result<Response> {
    let (program, args) = argv.split_first().context("empty plugin exec")?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawning oneshot plugin {program}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        serde_json::to_writer(&mut stdin, req)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
    }

    let stdout = child.stdout.take().context("missing oneshot stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("plugin-oneshot".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    let _ = tx.send(line);
                    break;
                }
            }
        })
        .context("spawning oneshot reader")?;

    let line = match rx.recv_timeout(timeout) {
        Ok(line) => {
            let _ = child.wait();
            line
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            bail!("oneshot plugin timed out after {} ms", timeout.as_millis());
        }
    };
    serde_json::from_str(&line).context("invalid JSON response from oneshot plugin")
}

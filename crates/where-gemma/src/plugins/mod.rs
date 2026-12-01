//! Plugin discovery, prefix routing, built-in + external queries, and idle worker reaping.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use where_gemma_plugin::{Action, Item, Provider, Request, Response};

use crate::index::store::Scope;

mod worker;

use worker::{Mode, Worker, run_oneshot};

pub const WORKER_IDLE_REAP: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub prefixes: Vec<String>,
    pub unscoped: bool,
    pub builtin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginScope {
    pub id: String,
    pub name: String,
    pub prefix: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginHit {
    pub plugin_id: String,
    pub plugin_name: String,
    /// Stable identity (`plugin://<id>/<item_id>`) so launcher selection tracking keeps working.
    pub key: PathBuf,
    pub item: Item,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    name: String,
    #[serde(default)]
    prefixes: Vec<String>,
    #[serde(default)]
    unscoped: bool,
    #[serde(default)]
    mode: Mode,
    exec: Vec<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

struct ExternalPlugin {
    id: String,
    name: String,
    prefixes: Vec<String>,
    unscoped: bool,
    mode: Mode,
    argv: Vec<String>,
    dir: PathBuf,
    timeout: Duration,
    raw_toml: String,
    worker: Option<Worker>,
}

impl ExternalPlugin {
    fn query(&self, query: &str, scoped: bool) -> Result<Vec<Item>> {
        match &self.worker {
            Some(worker) => worker.query(query, scoped),
            None => {
                let req = Request::Query {
                    id: 1,
                    query: query.to_string(),
                    scoped,
                };
                match run_oneshot(&self.argv, &self.dir, &req, self.timeout)? {
                    Response::Results { items, .. } => Ok(items),
                    Response::Activated { .. } => bail!("unexpected activation response to query"),
                }
            }
        }
    }

    fn activate(&self, item_id: &str, secondary: bool) -> Result<Option<Action>> {
        match &self.worker {
            Some(worker) => worker.activate(item_id, secondary),
            None => {
                let req = Request::Activate {
                    id: item_id.to_string(),
                    secondary,
                };
                match run_oneshot(&self.argv, &self.dir, &req, self.timeout)? {
                    Response::Activated { ok, error, action } => {
                        if ok {
                            Ok(action)
                        } else {
                            bail!("{}", error.unwrap_or_else(|| "plugin failed".into()))
                        }
                    }
                    Response::Results { .. } => {
                        bail!("unexpected query response to activation")
                    }
                }
            }
        }
    }
}

type DirStamp = Vec<(PathBuf, Option<SystemTime>)>;

/// Hosts built-in Rust providers alongside external NDJSON plugins from `<config>/plugins/`.
pub struct Registry {
    builtins: Vec<Box<dyn Provider>>,
    external: RwLock<Vec<Arc<ExternalPlugin>>>,
    dir: PathBuf,
    dir_stamp: Mutex<Option<DirStamp>>,
    reap_scheduled: AtomicBool,
}

impl Registry {
    pub fn new() -> Self {
        let env = where_gemma_builtins::RepoEnv {
            roots: crate::config::get().roots(),
            excluded: Some(Arc::new(|p| crate::config::get().excluded(p, true))),
            editor: crate::desktop::open::project_editor(),
            terminal: Some(Arc::new(crate::desktop::apps::terminal_in_dir)),
        };
        Self::with_dir_and_env(
            crate::config::config_dir().join("plugins"),
            env,
            where_gemma_builtins::BrowserEnv::current(),
            crate::config::get().web_search(),
        )
    }

    #[cfg(test)]
    pub fn from_dir(dir: PathBuf) -> Self {
        Self::with_dir_and_env(
            dir,
            where_gemma_builtins::RepoEnv::default(),
            where_gemma_builtins::BrowserEnv::default(),
            where_gemma_builtins::WebSearchEnv::default(),
        )
    }

    fn with_dir_and_env(
        dir: PathBuf,
        repo_env: where_gemma_builtins::RepoEnv,
        browser_env: where_gemma_builtins::BrowserEnv,
        web_search_env: where_gemma_builtins::WebSearchEnv,
    ) -> Self {
        let reg = Self {
            builtins: where_gemma_builtins::all(repo_env, browser_env, web_search_env),
            external: RwLock::new(Vec::new()),
            dir,
            dir_stamp: Mutex::default(),
            reap_scheduled: AtomicBool::new(false),
        };
        reg.reload();
        reg
    }

    /// Scans `<config>/plugins/*/plugin.toml`, keeping unchanged workers alive.
    pub fn reload(&self) {
        for b in self.builtins.iter().filter(|b| !b.on_demand()) {
            b.refresh();
        }
        let mut entries: Vec<_> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .collect();
        entries.sort_by_key(|e| e.file_name());

        let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let mut now_stamp = vec![(self.dir.clone(), mtime(&self.dir))];
        for entry in &entries {
            let manifest = entry.path().join("plugin.toml");
            now_stamp.push((manifest.clone(), mtime(&manifest)));
        }
        {
            let guard = self.dir_stamp.lock().unwrap();
            if guard.as_ref().is_some_and(|was| was == &now_stamp) {
                return;
            }
        }

        let mut taken_prefixes: HashSet<String> = self
            .builtins
            .iter()
            .flat_map(|p| p.prefixes().into_iter().map(str::to_string))
            .collect();
        let existing: Vec<Arc<ExternalPlugin>> = self.external.read().unwrap().clone();
        let mut loaded = Vec::new();

        for entry in entries {
            let dir = entry.path();
            let id = entry.file_name().to_string_lossy().into_owned();
            let manifest_path = dir.join("plugin.toml");
            let Ok(raw_toml) = std::fs::read_to_string(&manifest_path) else {
                continue;
            };
            if let Some(kept) = existing
                .iter()
                .find(|p| p.id == id && p.dir == dir && p.raw_toml == raw_toml)
                && kept
                    .prefixes
                    .iter()
                    .all(|p| !taken_prefixes.contains(p.as_str()))
            {
                taken_prefixes.extend(kept.prefixes.iter().cloned());
                loaded.push(kept.clone());
                continue;
            }
            match load_external(&id, &dir, raw_toml, &mut taken_prefixes) {
                Ok(plugin) => loaded.push(Arc::new(plugin)),
                Err(e) => eprintln!("where-gemma: plugin {id} skipped: {e:#}"),
            }
        }
        *self.external.write().unwrap() = loaded;
        *self.dir_stamp.lock().unwrap() = Some(now_stamp);
    }

    /// Loads the built-in `id` if it waits for its prefix to be used; says whether it did.
    /// Blocks on reading files, so never call on the UI thread.
    pub fn load(&self, id: &str) -> bool {
        let found = self.builtins.iter().find(|b| b.id() == id && b.on_demand());
        found.inspect(|b| b.refresh()).is_some()
    }

    pub fn has_external(&self) -> bool {
        !self.external.read().unwrap().is_empty()
    }

    pub fn list(&self) -> Vec<PluginInfo> {
        let mut out: Vec<PluginInfo> = self
            .builtins
            .iter()
            .map(|b| PluginInfo {
                id: b.id().to_string(),
                name: b.name().to_string(),
                prefixes: b.prefixes().into_iter().map(str::to_string).collect(),
                unscoped: b.unscoped(),
                builtin: true,
            })
            .collect();
        for p in self.external.read().unwrap().iter() {
            out.push(PluginInfo {
                id: p.id.clone(),
                name: p.name.clone(),
                prefixes: p.prefixes.clone(),
                unscoped: p.unscoped,
                builtin: false,
            });
        }
        out
    }

    pub fn is_oneshot(&self, id: &str) -> bool {
        self.external
            .read()
            .unwrap()
            .iter()
            .any(|p| p.id == id && p.mode == Mode::Oneshot)
    }

    /// Matches a built-in or external plugin prefix at the start of `typed`.
    pub fn split_prefix<'a>(&self, typed: &'a str) -> Option<(PluginScope, &'a str)> {
        let trimmed = typed.trim_start();
        let mut best: Option<(usize, PluginScope, &'a str)> = None;
        let strip = |prefix: &str| -> Option<&'a str> {
            let rest = trimmed.strip_prefix(prefix)?;
            // Leading-colon prefixes (`:g`, `:code`) require a word boundary so `:g` won't match `:gh`.
            if prefix.starts_with(':')
                && !rest.is_empty()
                && !rest.starts_with(char::is_whitespace)
            {
                return None;
            }
            Some(rest.trim_start())
        };
        for b in &self.builtins {
            for prefix in b.prefixes() {
                if let Some(rest) = strip(prefix)
                    && best.as_ref().is_none_or(|(len, ..)| prefix.len() > *len)
                {
                    best = Some((
                        prefix.len(),
                        PluginScope {
                            id: b.id().to_string(),
                            name: b.name().to_string(),
                            prefix: prefix.to_string(),
                        },
                        rest,
                    ));
                }
            }
        }
        for p in self.external.read().unwrap().iter() {
            for prefix in &p.prefixes {
                if let Some(rest) = strip(prefix.as_str())
                    && best.as_ref().is_none_or(|(len, ..)| prefix.len() > *len)
                {
                    best = Some((
                        prefix.len(),
                        PluginScope {
                            id: p.id.clone(),
                            name: p.name.clone(),
                            prefix: prefix.clone(),
                        },
                        rest,
                    ));
                }
            }
        }
        best.map(|(_, scope, rest)| (scope, rest))
    }

    /// Synchronous built-in query; safe on the UI thread.
    pub fn query_builtins(&self, scope_id: Option<&str>, query: &str) -> Vec<PluginHit> {
        let empty = query.trim().is_empty();
        let mut out = Vec::new();
        for b in &self.builtins {
            let scoped = scope_id == Some(b.id());
            if scope_id.is_some() && !scoped {
                continue;
            }
            if !scoped && (empty || !b.unscoped()) {
                continue;
            }
            for item in b.query(query, scoped) {
                out.push(hit(b.id(), b.name(), item));
            }
        }
        out.sort_by_key(|h| Reverse(h.item.priority));
        out
    }

    /// Queries external plugins; blocks up to each plugin's timeout, so never call on the UI thread.
    pub fn query_external(&self, scope_id: Option<&str>, query: &str) -> Vec<PluginHit> {
        let empty = query.trim().is_empty();
        let plugins = self.external.read().unwrap().clone();
        let mut out = Vec::new();
        for p in plugins {
            let scoped = scope_id == Some(p.id.as_str());
            if scope_id.is_some() && !scoped {
                continue;
            }
            if !scoped && (empty || !p.unscoped) {
                continue;
            }
            match p.query(query, scoped) {
                Ok(items) => {
                    for item in items {
                        out.push(hit(&p.id, &p.name, item));
                    }
                }
                Err(e) => eprintln!("where-gemma: plugin {} query failed: {e:#}", p.id),
            }
        }
        out.sort_by_key(|h| Reverse(h.item.priority));
        out
    }

    pub fn activate(
        &self,
        plugin_id: &str,
        item_id: &str,
        secondary: bool,
    ) -> Result<Option<Action>> {
        if let Some(b) = self.builtins.iter().find(|b| b.id() == plugin_id) {
            return b
                .activate(item_id, secondary)
                .map_err(|e| anyhow::anyhow!("{e}"));
        }
        let plugin = self
            .external
            .read()
            .unwrap()
            .iter()
            .find(|p| p.id == plugin_id)
            .cloned()
            .with_context(|| format!("unknown plugin {plugin_id}"))?;
        plugin.activate(item_id, secondary)
    }

    pub fn reap_idle(&self) {
        let plugins = self.external.read().unwrap().clone();
        for p in plugins {
            if let Some(worker) = &p.worker {
                worker.reap_if_idle(WORKER_IDLE_REAP);
            }
        }
    }

    pub fn has_running_workers(&self) -> bool {
        let plugins = self.external.read().unwrap().clone();
        plugins
            .iter()
            .any(|p| p.worker.as_ref().is_some_and(Worker::is_running))
    }

    pub fn start_reaper(&self) -> bool {
        !self.reap_scheduled.swap(true, Ordering::AcqRel)
    }

    pub fn finish_reaper(&self) {
        self.reap_scheduled.store(false, Ordering::Release);
    }
}

pub(crate) fn hit(plugin_id: &str, plugin_name: &str, item: Item) -> PluginHit {
    PluginHit {
        plugin_id: plugin_id.to_string(),
        plugin_name: plugin_name.to_string(),
        key: PathBuf::from(format!("plugin://{plugin_id}/{}", item.id)),
        item,
    }
}

fn load_external(
    id: &str,
    dir: &Path,
    raw_toml: String,
    taken_prefixes: &mut HashSet<String>,
) -> Result<ExternalPlugin> {
    let manifest: Manifest = toml::from_str(&raw_toml).context("parsing plugin.toml")?;
    let name = manifest.name.trim().to_string();
    anyhow::ensure!(!name.is_empty(), "manifest name is empty");

    let mut prefixes = Vec::new();
    for p in manifest.prefixes {
        let p = p.trim().to_string();
        if p.is_empty() {
            continue;
        }
        anyhow::ensure!(
            p.ends_with(':') || p.ends_with('='),
            "prefix {p:?} must end with ':' or '='"
        );
        anyhow::ensure!(
            Scope::split(&p).is_none() && !taken_prefixes.contains(&p),
            "prefix {p:?} collides with an existing scope"
        );
        prefixes.push(p);
    }

    let unscoped = match manifest.mode {
        Mode::Worker => manifest.unscoped,
        // Oneshot spawns a process per query, so never trigger it on unscoped keystrokes.
        Mode::Oneshot => false,
    };
    anyhow::ensure!(
        unscoped || !prefixes.is_empty(),
        "plugin must set unscoped = true or define at least one prefix"
    );

    let argv = resolve_exec(&manifest.exec, dir)?;
    let default_ms = match manifest.mode {
        Mode::Worker => 150,
        Mode::Oneshot => 500,
    };
    let timeout = Duration::from_millis(manifest.timeout_ms.unwrap_or(default_ms).clamp(50, 2000));
    let worker = (manifest.mode == Mode::Worker)
        .then(|| Worker::new(argv.clone(), dir.to_path_buf(), timeout));
    taken_prefixes.extend(prefixes.iter().cloned());

    Ok(ExternalPlugin {
        id: id.to_string(),
        name,
        prefixes,
        unscoped,
        mode: manifest.mode,
        argv,
        dir: dir.to_path_buf(),
        timeout,
        raw_toml,
        worker,
    })
}

fn resolve_exec(exec: &[String], plugin_dir: &Path) -> Result<Vec<String>> {
    anyhow::ensure!(
        !exec.is_empty() && !exec[0].trim().is_empty(),
        "exec must be a non-empty command array"
    );
    let mut argv = exec.to_vec();
    let first = Path::new(&argv[0]);
    if first.is_relative() && argv[0].contains('/') {
        let base = plugin_dir.canonicalize().context("plugin dir missing")?;
        let resolved = plugin_dir
            .join(first)
            .canonicalize()
            .with_context(|| format!("missing plugin executable {}", argv[0]))?;
        anyhow::ensure!(
            resolved.starts_with(&base) && resolved.is_file(),
            "plugin executable {} escapes plugin directory",
            argv[0]
        );
        argv[0] = resolved.to_string_lossy().into_owned();
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wg-plugin-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_exec(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn manifest_rejects_collisions_and_forces_oneshot_scoped() {
        let root = temp_dir("manifest");
        let p_collide = root.join("bad-prefix");
        std::fs::create_dir_all(&p_collide).unwrap();
        write_exec(&p_collide.join("run.py"), "#!/usr/bin/env python3\n");
        std::fs::write(
            p_collide.join("plugin.toml"),
            "name = \"Bad\"\nprefixes = [\":p\"]\nexec = [\"./run.py\"]\n",
        )
        .unwrap();

        let p_built = root.join("bad-calc");
        std::fs::create_dir_all(&p_built).unwrap();
        write_exec(&p_built.join("run.py"), "#!/usr/bin/env python3\n");
        std::fs::write(
            p_built.join("plugin.toml"),
            "name = \"Dup\"\nprefixes = [\"=\"]\nexec = [\"./run.py\"]\n",
        )
        .unwrap();

        let p_one = root.join("oneshot");
        std::fs::create_dir_all(&p_one).unwrap();
        write_exec(&p_one.join("run.py"), "#!/usr/bin/env python3\n");
        std::fs::write(
            p_one.join("plugin.toml"),
            "name = \"One\"\nprefixes = [\"one:\"]\nunscoped = true\nmode = \"oneshot\"\nexec = [\"./run.py\"]\n",
        )
        .unwrap();

        let reg = Registry::from_dir(root.clone());
        let ext = reg.external.read().unwrap();
        assert_eq!(ext.len(), 1);
        assert_eq!(ext[0].id, "oneshot");
        assert!(!ext[0].unscoped);
        assert!(reg.is_oneshot("oneshot"));
        drop(ext);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worker_queries_activates_reaps_and_kills_on_timeout() {
        let root = temp_dir("worker");
        let p_dir = root.join("demo");
        std::fs::create_dir_all(&p_dir).unwrap();
        write_exec(
            &p_dir.join("worker.py"),
            r#"#!/usr/bin/env python3
import json, sys, time
for line in sys.stdin:
    req = json.loads(line)
    if req["type"] == "query":
        q = req["query"]
        if q == "slow":
            time.sleep(1.0)
        resp = {
            "type": "results",
            "id": req["id"],
            "items": [{
                "id": "demo-1",
                "title": f"got:{q}",
                "subtitle": "from py",
                "icon": "terminal",
                "priority": 85,
                "action": {"kind": "callback"}
            }]
        }
    elif req["type"] == "activate":
        resp = {
            "type": "activated",
            "ok": True,
            "action": {"kind": "copy", "text": f"done:{req['id']}:{req['secondary']}"}
        }
    print(json.dumps(resp), flush=True)
"#,
        );
        std::fs::write(
            p_dir.join("plugin.toml"),
            "name = \"Demo\"\nprefixes = [\"demo:\"]\nunscoped = false\ntimeout_ms = 120\nexec = [\"./worker.py\"]\n",
        )
        .unwrap();

        let reg = Registry::from_dir(root.clone());
        let first_ptr = Arc::as_ptr(&reg.external.read().unwrap()[0]);
        reg.reload();
        assert_eq!(first_ptr, Arc::as_ptr(&reg.external.read().unwrap()[0]));

        let (scope, rest) = reg.split_prefix("demo: hello").unwrap();
        assert_eq!(scope.id, "demo");
        assert_eq!(rest, "hello");

        let hits = reg.query_external(Some("demo"), "hello");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item.title, "got:hello");

        let action = reg.activate("demo", "demo-1", true).unwrap();
        assert_eq!(
            action,
            Some(Action::Copy {
                text: "done:demo-1:True".into()
            })
        );

        // Slow response times out cleanly and kills the hung worker.
        let timed_out = reg.query_external(Some("demo"), "slow");
        assert!(timed_out.is_empty());
        assert!(
            !reg.external.read().unwrap()[0]
                .worker
                .as_ref()
                .unwrap()
                .is_running()
        );

        // Respawn on next valid query, then idle-reap.
        let hits = reg.query_external(Some("demo"), "again");
        assert_eq!(hits.len(), 1);
        let plugin = reg.external.read().unwrap()[0].clone();
        let worker = plugin.worker.as_ref().unwrap();
        assert!(worker.is_running());
        worker.reap_if_idle(Duration::ZERO);
        assert!(!worker.is_running());
        drop(plugin);

        std::fs::remove_dir_all(&root).unwrap();
    }
}

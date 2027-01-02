//! `(server, root)` → one client, spawned once and reaped when quiet (`#1621`).
//!
//! Everything a language server costs is paid here, once:
//!
//! - **One client per `(server, root)`.** Two edits of two files in one project share a server,
//!   and two projects do not. The root is the nearest ancestor that looks like a project
//!   (`Cargo.toml`, `.git`, `package.json`, …), which is what makes sibling git worktrees two roots
//!   instead of one — each worktree has its own `.git` and its own crate.
//! - **A multi-root server attaches, it does not multiply.** A Python type checker is the known
//!   case: it advertises `workspace.workspaceFolders.support` and expects
//!   `workspace/didChangeWorkspaceFolders` for the second root, not a second copy of itself
//!   (which would be a second type-checking process per worktree, each one re-reading the same
//!   site-packages).
//! - **A broken pair is named once.** A missing binary, a server that dies during the handshake, a
//!   server that never answers `initialize`: the failure is recorded with what it cost and
//!   `broken_retry_seconds` decides when to try again (`0` — the shipped value — means never). A
//!   missing `rust-analyzer` therefore costs one timeout per session rather than one per edit.
//! - **An idle client is reaped, not killed mid-turn.** [`Registry::reap_idle`] is called from the
//!   service loop on a timer; a client with no traffic past `idle_reap_seconds` (never below 30 s)
//!   is shut down properly — `shutdown`, `exit`, then a kill if it is still there.
//! - **Checks of one path run one at a time.** [`Registry::lock_path`] hands out a per-path guard:
//!   two `didChange`s of one document in flight at once would each satisfy the other's wait, and
//!   the diff that decides "what this edit introduced" would be computed against the wrong
//!   baseline. Different paths never wait on each other.
//!
//! Nothing here is reached at all when `[lsp] enabled = false`: [`Registry::client_for_edit`]
//! answers [`Routed::Off`] before it looks at a server, spawns nothing, and starts no task.

use crate::lsp::{extension, Client, Failure, LspConfig, ServerSpec};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// The directories that make a file's ancestor a project root of its own.
const PROJECT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "pyproject.toml",
    "setup.py",
    "package.json",
    "go.mod",
    "compile_commands.json",
];

/// The registry key: one server, one root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub server: String,
    pub root: PathBuf,
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} @ {}", self.server, self.root.display())
    }
}

/// A `(server, root)` that could not be used, what it cost, and whether it has been said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    pub at: Instant,
    pub why: String,
    /// The wall-clock the failure actually cost — a spawn that failed instantly, or the whole
    /// `initialize` timeout. `doctor` reports it as "the one timeout this cost".
    pub cost: Duration,
    /// Set once the sentence has been said, so the rest of the session is silence.
    pub named: bool,
}

/// What an edit found when it asked for a server.
#[derive(Debug, Clone)]
pub enum Routed {
    /// `[lsp] enabled = false`, or `wait_mode = "off"`: nothing was spawned, nothing was read.
    Off,
    /// No declared server answers for this extension. Silence, not a failure: most files in most
    /// projects have no server, and saying so on every `.md` edit would be noise.
    Unclaimed { ext: String },
    /// A client, possibly freshly spawned, ready for a document sync.
    Ready(Arc<Client>),
    /// Nothing to check with, and why. The sentence is only non-empty the first time.
    Failed(Failure),
}

/// Every client this process has started.
pub struct Registry {
    /// One async mutex around the whole lookup: two edits racing for the same project must not
    /// both spawn a server (the second would lose its `initialize` to a second process's
    /// diagnostics). A spawn is the only slow thing under this lock, and it happens at most once.
    gate: Mutex<()>,
    clients: Mutex<HashMap<Key, Arc<Client>>>,
    /// A plain mutex, not an async one: the broken set is written and read without ever awaiting,
    /// and `doctor` has to read it from a sync function.
    broken: std::sync::Mutex<HashMap<Key, Broken>>,
    last_used: Mutex<HashMap<Key, Instant>>,
    /// One mutex per path, so checks of one document never overlap and checks of two never wait.
    paths: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            gate: Mutex::new(()),
            clients: Mutex::new(HashMap::new()),
            broken: std::sync::Mutex::new(HashMap::new()),
            last_used: Mutex::new(HashMap::new()),
            paths: Mutex::new(HashMap::new()),
        }
    }

    /// What an edit of `path` may check against, in the workspace `workspace`.
    ///
    /// This is the whole entry point the write path needs, and it is the one place the
    /// off-by-default rule is enforced: a disabled config answers [`Routed::Off`] before any
    /// server is looked at.
    pub async fn client_for_edit(&self, cfg: &LspConfig, path: &Path, workspace: &Path) -> Routed {
        if !cfg.enabled || cfg.wait_mode == crate::lsp::WaitMode::Off {
            return Routed::Off;
        }
        let ext = extension(path);
        let Some(spec) = cfg.server_for(&ext) else {
            return Routed::Unclaimed { ext };
        };
        let root = project_root(path, workspace);
        match self.client_for(cfg, spec, &root).await {
            Ok(client) => Routed::Ready(client),
            Err(failure) => Routed::Failed(failure),
        }
    }

    /// The client for one `(server, root)`, spawning or attaching as needed.
    pub async fn client_for(
        &self,
        cfg: &LspConfig,
        spec: &ServerSpec,
        root: &Path,
    ) -> Result<Arc<Client>, Failure> {
        let key = Key {
            server: spec.name.clone(),
            root: root.to_path_buf(),
        };
        let _gate = self.gate.lock().await;

        let cached = self.clients.lock().await.get(&key).cloned();
        if let Some(client) = cached {
            if client.is_alive() {
                self.touch(&key).await;
                return Ok(client);
            }
            // `#1798`: the server exited — a crash, a framing error, an OOM kill — and the channel
            // every later edit would write through is closed. Keeping the key made those edits
            // wait out their `publish_after` budget and read `None`, which is a write verdict that
            // silently stops for the rest of the session. The dead client is *not* shut down here:
            // its reader task and child are already gone, and another root may still hold the
            // `Arc`. `clients` first, then `last_used`, never both at once — the order `reap_idle`
            // takes them in, under the gate it shares with this function.
            self.clients.lock().await.remove(&key);
            self.last_used.lock().await.remove(&key);
        }

        // The broken set, before any spawn: this is what makes a missing binary cost one timeout
        // per session instead of one per edit.
        {
            let mut broken = self.broken.lock().unwrap();
            if let Some(entry) = broken.get_mut(&key) {
                let retry = cfg.broken_retry_seconds;
                let expired = retry > 0 && entry.at.elapsed() >= Duration::from_secs(retry);
                if !expired {
                    let first = !entry.named;
                    entry.named = true;
                    return Err(Failure::Broken {
                        server: spec.name.clone(),
                        why: entry.why.clone(),
                        cost: entry.cost,
                        first,
                    });
                }
                broken.remove(&key);
            }
        }

        // Another root of a server that accepts workspace folders: attach, never spawn a second
        // copy. A worktree pair is the case that matters. A dead client is not a candidate: it
        // would answer `attach_root` and hand back a key pointing at nothing (`#1798`).
        let attachable = {
            let clients = self.clients.lock().await;
            clients
                .iter()
                .find(|(k, client)| {
                    k.server == spec.name
                        && client.supports_workspace_folders()
                        && client.is_alive()
                })
                .map(|(_, client)| Arc::clone(client))
        };
        if let Some(client) = attachable {
            if client.attach_root(root).await {
                self.clients
                    .lock()
                    .await
                    .insert(key.clone(), Arc::clone(&client));
                self.touch(&key).await;
                return Ok(client);
            }
        }

        let started = Instant::now();
        match Client::spawn(spec, root).await {
            Ok(client) => {
                let client = Arc::new(client);
                self.clients
                    .lock()
                    .await
                    .insert(key.clone(), Arc::clone(&client));
                self.last_used.lock().await.insert(key, Instant::now());
                Ok(client)
            }
            Err(failure) => {
                let cost = started.elapsed();
                let why = failure.why();
                self.broken.lock().unwrap().insert(
                    key,
                    Broken {
                        at: Instant::now(),
                        why: why.clone(),
                        cost,
                        named: true,
                    },
                );
                Err(Failure::Broken {
                    server: spec.name.clone(),
                    why,
                    cost,
                    first: true,
                })
            }
        }
    }

    /// Record that a client was just used, so the reaper leaves it alone.
    async fn touch(&self, key: &Key) {
        self.last_used
            .lock()
            .await
            .insert(key.clone(), Instant::now());
    }

    /// Every pair in the broken set, for `doctor`.
    pub fn broken(&self) -> Vec<(Key, Broken)> {
        let mut out: Vec<(Key, Broken)> = self
            .broken
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect();
        out.sort_by(|a, b| a.0.server.cmp(&b.0.server).then(a.0.root.cmp(&b.0.root)));
        out
    }

    /// Every live client, for `doctor` and for a test that wants to count processes.
    pub async fn clients(&self) -> Vec<(Key, Arc<Client>)> {
        let mut out: Vec<(Key, Arc<Client>)> = self
            .clients
            .lock()
            .await
            .iter()
            .map(|(key, client)| (key.clone(), Arc::clone(client)))
            .collect();
        out.sort_by(|a, b| a.0.server.cmp(&b.0.server).then(a.0.root.cmp(&b.0.root)));
        out
    }

    /// Shut down every client whose last traffic is older than `idle`.
    ///
    /// Called from the service loop on a timer. Returns the pairs that were reaped. Only idle
    /// clients are touched: a server killed in the middle of a turn costs the next edit a full
    /// `initialize`, which is precisely the cost this feature is not allowed to add.
    pub async fn reap_idle(&self, idle: Duration) -> Vec<Key> {
        let now = Instant::now();
        // `#2359`: `client_for` holds `gate` from the cached lookup through the insert of the key
        // it returns, so the reaper holds it too. Collecting the idle keys and removing them is one
        // step: a client handed out (or attached to a new root) in between must not be shut down,
        // and a key inserted there must not be left pointing at a server this loop killed. The
        // gate is dropped before `shutdown`, which waits on a child process.
        //
        // `clients` before `last_used`, the order `shutdown_all` uses, so two reapers cannot deadlock.
        let (idle_keys, doomed) = {
            let _gate = self.gate.lock().await;
            let mut clients = self.clients.lock().await;
            let mut used = self.last_used.lock().await;
            let idle_keys: Vec<Key> = clients
                .keys()
                .filter(|key| {
                    used.get(*key)
                        .map(|last| now.duration_since(*last) >= idle)
                        // A client with no last-used entry has never checked anything.
                        .unwrap_or(true)
                })
                .cloned()
                .collect();
            let mut doomed: Vec<Arc<Client>> = Vec::new();
            for key in &idle_keys {
                used.remove(key);
                let Some(client) = clients.remove(key) else {
                    continue;
                };
                // `#1656`: one `Arc<Client>` can be attached to several roots (a server that declares
                // `workspaceFolders`), and reaping one key must not kill the server another root is
                // still editing through — the check in flight there would read `None` from
                // `publish_after`, which reads as clean, and the key left behind would point at a dead
                // process for the rest of the session. The process goes when the last key does.
                let still_held = clients.values().any(|other| Arc::ptr_eq(other, &client));
                if !still_held {
                    doomed.push(client);
                }
            }
            (idle_keys, doomed)
        };
        for client in doomed {
            client.shutdown().await;
        }
        idle_keys
    }

    /// Stop every client. For the end of a run that spawned one.
    ///
    /// `#3199`: acquire `self.gate` before draining (matching `reap_idle`) and deduplicate shared
    /// multi-root `Arc<Client>` entries by `Arc::ptr_eq` so each server shuts down once.
    pub async fn shutdown_all(&self) {
        let clients: Vec<Arc<Client>> = {
            let _gate = self.gate.lock().await;
            let mut unique: Vec<Arc<Client>> = Vec::new();
            for (_, client) in self.clients.lock().await.drain() {
                if !unique.iter().any(|existing| Arc::ptr_eq(existing, &client)) {
                    unique.push(client);
                }
            }
            self.last_used.lock().await.clear();
            unique
        };
        for client in clients {
            client.shutdown().await;
        }
    }

    /// The guard that serialises checks of one path, and only that path.
    pub async fn lock_path(&self, path: &Path) -> OwnedMutexGuard<()> {
        let slot = {
            let mut paths = self.paths.lock().await;
            // A bounded map: a path nobody writes again does not need its mutex forever. Entries
            // nobody holds (strong count 1 here) are dropped when the map gets large.
            if paths.len() > 256 {
                paths.retain(|_, slot| Arc::strong_count(slot) > 1);
            }
            Arc::clone(
                paths
                    .entry(path.to_path_buf())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        slot.lock_owned().await
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide registry.
///
/// One process, one set of servers: the agent runs several sessions in one process, and a
/// per-session registry would be a `rust-analyzer` per session over one crate. Sessions are kept
/// apart by what they are *told* (each check's baseline and notes are its own), not by having a
/// private server.
pub fn global() -> &'static Registry {
    static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);
    &REGISTRY
}

/// The project a file belongs to: the nearest ancestor that looks like one, capped at `workspace`.
///
/// Sibling git worktrees are the case this exists for: each one carries its own `.git` (a file, in
/// a worktree) and its own crate, so a server rooted at the main tree would answer about the wrong
/// files — or about a file that does not exist in its view at all.
pub fn project_root(path: &Path, workspace: &Path) -> PathBuf {
    let start = path.parent().unwrap_or(path);
    if !start.starts_with(workspace) {
        return workspace.to_path_buf();
    }
    let mut dir = start;
    loop {
        if PROJECT_MARKERS
            .iter()
            .any(|marker| dir.join(marker).exists())
        {
            return dir.to_path_buf();
        }
        if dir == workspace {
            break;
        }
        match dir.parent() {
            Some(parent) if parent.starts_with(workspace) && parent != dir => dir = parent,
            _ => break,
        }
    }
    workspace.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_project_marker_wins_and_the_workspace_is_the_ceiling() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();
        let crate_dir = workspace.join("crates/inner");
        std::fs::create_dir_all(&crate_dir).unwrap();
        std::fs::write(workspace.join("Cargo.toml"), "[workspace]").unwrap();
        std::fs::write(crate_dir.join("Cargo.toml"), "[package]").unwrap();
        let file = crate_dir.join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();

        // The nearest marker is the crate's own `Cargo.toml`, not the workspace one.
        assert_eq!(project_root(&file, workspace), crate_dir);
        // A file with no marker above it inside the workspace roots at the workspace.
        let loose = workspace.join("notes/todo.txt");
        std::fs::create_dir_all(loose.parent().unwrap()).unwrap();
        std::fs::write(&loose, "").unwrap();
        assert_eq!(project_root(&loose, workspace), workspace);
        // A file outside the workspace roots at the workspace, never at its own directory.
        assert_eq!(project_root(Path::new("/etc/hosts"), workspace), workspace);
    }

    /// `#2359`: `client_for` holds `gate` from the cached lookup through the insert of the key it
    /// returns, so the reaper has to hold the same gate — otherwise it could collect a client
    /// `client_for` had just handed out (or was attaching under a new root) and shut it down,
    /// leaving that key on a dead server. Here the gate stands in for a `client_for` in flight: the
    /// reaper must not pass it.
    #[tokio::test]
    async fn the_reaper_waits_for_the_gate_a_client_is_handed_out_under() {
        let registry = Arc::new(Registry::new());
        let gate = registry.gate.lock().await;
        let reaper = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move { registry.reap_idle(Duration::ZERO).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !reaper.is_finished(),
            "reap_idle removed keys while the gate a client is handed out under was held"
        );
        drop(gate);
        assert!(reaper.await.unwrap().is_empty());
    }
}

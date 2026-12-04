//! The views the page shows after a gate has ended.
//!
//! Once a gate has resolved, the page shows the Rollout as it was when the
//! gate ended, never as it is now: a later deploy would otherwise rewrite
//! what an old Run's page says. Each wait (`<run>/<step>/<attempt>`) keeps
//! one [`Snapshot`]:
//!
//! - while the gate waits, every live read the page makes replaces it, so
//!   a gate that ends some other way (it expires, a person rejects it, the
//!   plugin restarts) still has the last view the page showed;
//! - when the plugin answers the gate, it stores the view built from the
//!   same read that decided the answer, marked `final`, before it sends the
//!   answer. A final snapshot is never replaced.
//!
//! Snapshots live in memory (at most [`MAX_IN_MEMORY`]) and, when the
//! installation has a volume at `/data`, on disk under `snapshots/`, one
//! file per wait, so they outlive a restart. Files older than
//! [`DISK_RETENTION`] are removed at start.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::view::RolloutView;

/// The most snapshots kept in memory; past it the oldest is dropped (it
/// stays on disk when there is one).
pub const MAX_IN_MEMORY: usize = 2048;
/// How long a snapshot file is kept.
pub const DISK_RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// When the view was read (Unix ms).
    pub taken_at: i64,
    /// Taken by the plugin as it answered the gate.
    #[serde(rename = "final")]
    pub is_final: bool,
    /// `passed` or `failed` for a final snapshot.
    pub outcome: Option<String>,
    pub view: RolloutView,
}

/// Now, in Unix ms.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The key of one wait.
pub fn wait_key(run: &str, step: &str, attempt: &str) -> String {
    format!("{run}/{step}/{attempt}")
}

/// The store. Cheap to clone; clones share it.
#[derive(Clone, Default)]
pub struct Snapshots {
    memory: Arc<Mutex<HashMap<String, Snapshot>>>,
    dir: Option<PathBuf>,
}

impl Snapshots {
    /// A store in memory only.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// A store that also writes under `<data_dir>/snapshots`. Files past
    /// [`DISK_RETENTION`] are removed now. A directory that cannot be made
    /// leaves the store in memory only.
    pub fn open(data_dir: Option<&Path>) -> Self {
        let Some(data_dir) = data_dir else {
            return Self::in_memory();
        };
        let dir = data_dir.join("snapshots");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!(dir = %dir.display(), error = %e, "rollouts: snapshots kept in memory only");
            return Self::in_memory();
        }
        prune(&dir);
        Self {
            memory: Arc::default(),
            dir: Some(dir),
        }
    }

    fn file(&self, key: &str) -> Option<PathBuf> {
        // Hex: a key holds `/` and ids from the gate API; hex names one file
        // in the directory whatever they are.
        let name: String = key.bytes().map(|b| format!("{b:02x}")).collect();
        self.dir.as_ref().map(|d| d.join(format!("{name}.json")))
    }

    /// Keep `snapshot` under each of `keys`, unless a final one is already
    /// kept there.
    pub fn put(&self, keys: &[String], snapshot: &Snapshot) {
        for key in keys {
            {
                let mut memory = self.memory.lock().unwrap_or_else(|p| p.into_inner());
                if !snapshot.is_final {
                    let kept_final = memory
                        .get(key)
                        .map(|s| s.is_final)
                        .or_else(|| self.read_file(key).map(|s| s.is_final))
                        .unwrap_or(false);
                    if kept_final {
                        continue;
                    }
                }
                // The same view read again: only its time moves, and the
                // file is not written again for it.
                if let Some(kept) = memory.get_mut(key) {
                    if kept.view == snapshot.view && kept.is_final == snapshot.is_final {
                        kept.taken_at = snapshot.taken_at;
                        continue;
                    }
                }
                if memory.len() >= MAX_IN_MEMORY && !memory.contains_key(key) {
                    if let Some(oldest) = memory
                        .iter()
                        .min_by_key(|(_, s)| s.taken_at)
                        .map(|(k, _)| k.clone())
                    {
                        memory.remove(&oldest);
                    }
                }
                memory.insert(key.clone(), snapshot.clone());
            }
            self.write_file(key, snapshot);
        }
    }

    /// The snapshot kept for `key`, from memory or disk.
    pub fn get(&self, key: &str) -> Option<Snapshot> {
        if let Some(s) = self
            .memory
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
        {
            return Some(s.clone());
        }
        let s = self.read_file(key)?;
        self.memory
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(key.to_string())
            .or_insert_with(|| s.clone());
        Some(s)
    }

    fn read_file(&self, key: &str) -> Option<Snapshot> {
        let bytes = std::fs::read(self.file(key)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Write by a temporary file and a rename, so a crash leaves the old
    /// file or the new one, never half of one.
    fn write_file(&self, key: &str, snapshot: &Snapshot) {
        let Some(path) = self.file(key) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        let written = serde_json::to_vec(snapshot)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = written {
            tracing::warn!(file = %path.display(), error = %e, "rollouts: snapshot not written");
        }
    }
}

fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > DISK_RETENTION);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

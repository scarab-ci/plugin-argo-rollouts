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
//! - when the plugin answers the gate, it builds the view from the same
//!   read that decided the answer, and stores it marked `final` once the
//!   gate API accepts the answer. A final snapshot is never replaced.
//!
//! Snapshots live in memory (at most [`MAX_IN_MEMORY`]) and, when the
//! installation has a volume at `/data`, on disk under `snapshots/`, one
//! file per wait, so they outlive a restart. A file is named by the SHA-256
//! of its key, so a name is 64 hex characters whatever the ids in the key.
//! Files older than [`DISK_RETENTION`] are removed at start and on each
//! [`Snapshots::prune`] (the process calls it every [`PRUNE_INTERVAL`]).
//!
//! The memory map's lock is never held across a file read or write.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::view::RolloutView;

/// The most snapshots kept in memory; past it the oldest is dropped (it
/// stays on disk when there is one).
pub const MAX_IN_MEMORY: usize = 2048;
/// How long a snapshot file is kept.
pub const DISK_RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// How often the process removes snapshot files past [`DISK_RETENTION`].
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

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
    /// Held while a file is written, so two writes of one key land in the
    /// order of the memory map they copy.
    files: Arc<Mutex<()>>,
    dir: Option<PathBuf>,
}

/// Insert into `memory`, dropping the oldest snapshot first when it is full.
fn insert_capped(memory: &mut HashMap<String, Snapshot>, key: String, snapshot: Snapshot) {
    if memory.len() >= MAX_IN_MEMORY && !memory.contains_key(&key) {
        if let Some(oldest) = memory
            .iter()
            .min_by_key(|(_, s)| s.taken_at)
            .map(|(k, _)| k.clone())
        {
            memory.remove(&oldest);
        }
    }
    memory.insert(key, snapshot);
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
        let store = Self {
            dir: Some(dir),
            ..Self::default()
        };
        store.prune();
        store
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Snapshot>> {
        self.memory.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn file(&self, key: &str) -> Option<PathBuf> {
        let digest = Sha256::digest(key.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        self.dir.as_ref().map(|d| d.join(format!("{name}.json")))
    }

    /// Is a final snapshot kept under `key`, in memory or on disk?
    fn final_kept(&self, key: &str) -> bool {
        let in_memory = self.lock().get(key).map(|s| s.is_final);
        match in_memory {
            Some(is_final) => is_final,
            None => self.read_file(key).is_some_and(|s| s.is_final),
        }
    }

    /// Keep `snapshot` under each of `keys`, unless a final one is already
    /// kept there.
    pub fn put(&self, keys: &[String], snapshot: &Snapshot) {
        for key in keys {
            if !snapshot.is_final && self.final_kept(key) {
                continue;
            }
            {
                let mut memory = self.lock();
                // (a final one is kept, the same view is kept)
                let kept = memory.get(key).map(|k| {
                    (
                        k.is_final,
                        k.view == snapshot.view && k.is_final == snapshot.is_final,
                    )
                });
                match kept {
                    // A final one kept since the check above.
                    Some((true, _)) if !snapshot.is_final => continue,
                    // The same view read again: only its time moves, and the
                    // file is not written again for it.
                    Some((_, true)) => {
                        if let Some(k) = memory.get_mut(key) {
                            k.taken_at = snapshot.taken_at;
                        }
                        continue;
                    }
                    _ => insert_capped(&mut memory, key.clone(), snapshot.clone()),
                }
            }
            self.write_file(key);
        }
    }

    /// The snapshot kept for `key`, from memory or disk.
    pub fn get(&self, key: &str) -> Option<Snapshot> {
        let in_memory = self.lock().get(key).cloned();
        if in_memory.is_some() {
            return in_memory;
        }
        let s = self.read_file(key)?;
        let mut memory = self.lock();
        // A put since the read wins: it is the newer one.
        if let Some(kept) = memory.get(key) {
            return Some(kept.clone());
        }
        insert_capped(&mut memory, key.to_string(), s.clone());
        Some(s)
    }

    fn read_file(&self, key: &str) -> Option<Snapshot> {
        let bytes = std::fs::read(self.file(key)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Write what memory holds for `key` by a temporary file and a rename,
    /// so a crash leaves the old file or the new one, never half of one.
    /// The copy is taken under the file lock, so the last write is of the
    /// newest snapshot.
    fn write_file(&self, key: &str) {
        let Some(path) = self.file(key) else {
            return;
        };
        let _writing = self.files.lock().unwrap_or_else(|p| p.into_inner());
        let Some(snapshot) = self.lock().get(key).cloned() else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        let written = serde_json::to_vec(&snapshot)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(e) = written {
            tracing::warn!(file = %path.display(), error = %e, "rollouts: snapshot not written");
        }
    }

    /// Remove the snapshot files older than [`DISK_RETENTION`]. It reads
    /// the directory: call it off the async workers.
    pub fn prune(&self) {
        let Some(dir) = &self.dir else {
            return;
        };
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(taken_at: i64) -> Snapshot {
        let raw = serde_json::json!({
            "metadata": { "name": "web", "namespace": "payments" }
        });
        let r: crate::kube::Rollout = serde_json::from_value(raw).unwrap();
        Snapshot {
            taken_at,
            is_final: false,
            outcome: None,
            view: crate::view::rollout_view(&r, "web:1", &[], &[]),
        }
    }

    #[test]
    fn memory_holds_at_most_its_cap_through_put_and_get() {
        let dir = std::env::temp_dir().join(format!(
            "scarab-rollouts-snapshot-cap-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let disk = Snapshots::open(Some(&dir));
        disk.put(&["on-disk".to_string()], &snapshot(0));

        let store = Snapshots::open(Some(&dir));
        for i in 0..MAX_IN_MEMORY {
            store.lock().insert(format!("k{i}"), snapshot(i as i64 + 1));
        }
        store.put(&["one-more".to_string()], &snapshot(10_000));
        assert_eq!(store.lock().len(), MAX_IN_MEMORY);
        assert!(store.get("on-disk").is_some(), "read from its file");
        assert_eq!(store.lock().len(), MAX_IN_MEMORY);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! The views the page shows after a gate has ended.
//!
//! Once a gate has resolved, the page shows the Rollout as it was when the
//! gate ended, never as it is now: a later deploy would otherwise rewrite
//! what an old Run's page says. Each wait (`<run>/<step>/<attempt>`) keeps
//! one [`Snapshot`], of one of three kinds:
//!
//! - **a page's read**: while the gate waits, every live read the page
//!   makes replaces it, so a gate that ends some other way (it expires, a
//!   person rejects it, the plugin restarts) still has the last view the
//!   page showed;
//! - **provisional**: when the plugin answers the gate, it builds the view
//!   from the same read that decided the answer and keeps it before it
//!   sends the answer ([`Snapshots::put_provisional`]), so a restart right
//!   after the gate API accepts the answer still has it. A page's read
//!   never replaces it. If the gate API refuses the answer, what the wait
//!   held before is put back ([`Snapshots::discard`]);
//! - **final**: once the gate API accepts the answer, the provisional one
//!   is marked final ([`Snapshots::promote`]). A final snapshot is never
//!   replaced.
//!
//! Snapshots live in memory (at most [`MAX_IN_MEMORY`] of them and
//! [`MAX_IN_MEMORY_BYTES`] of their JSON) and, when the installation has a
//! volume at `/data`, on disk under `snapshots/`, one file per wait, so they
//! outlive a restart. Past either memory cap, a page's read goes first, the
//! oldest first; a provisional or final one goes only when no page's read
//! is left (it stays on disk when there is one). A file is named by the
//! SHA-256 of its key, so a name is 64 hex characters whatever the ids in
//! the key. Files older than [`DISK_RETENTION`] are removed at start and on
//! each [`Snapshots::prune`] (the process calls it every
//! [`PRUNE_INTERVAL`]).
//!
//! File reads and writes go through `tokio::fs`, on the blocking pool. The
//! memory map's lock is never held across one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::view::RolloutView;

/// The most snapshots kept in memory.
pub const MAX_IN_MEMORY: usize = 2048;
/// The most bytes of snapshots kept in memory, counted as their JSON.
pub const MAX_IN_MEMORY_BYTES: usize = 64 * 1024 * 1024;
/// How long a snapshot file is kept.
pub const DISK_RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// How often the process removes snapshot files past [`DISK_RETENTION`].
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// When the view was read (Unix ms).
    pub taken_at: i64,
    /// Taken by the plugin as it answered the gate, and the gate API
    /// accepted the answer.
    #[serde(rename = "final")]
    pub is_final: bool,
    /// Taken by the plugin as it answered the gate, before the gate API
    /// accepted the answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provisional: bool,
    /// `passed` or `failed` for a provisional or final snapshot.
    pub outcome: Option<String>,
    pub view: RolloutView,
}

impl Snapshot {
    /// A page's read 0, provisional 1, final 2.
    fn rank(&self) -> u8 {
        if self.is_final {
            2
        } else if self.provisional {
            1
        } else {
            0
        }
    }
}

/// May `new` replace `kept`? Never a final one; a provisional one only by
/// another provisional or a final one; within one kind, only by one read
/// as late or later.
fn replaces(new: &Snapshot, kept: &Snapshot) -> bool {
    kept.rank() < 2
        && (new.rank() > kept.rank()
            || (new.rank() == kept.rank() && new.taken_at >= kept.taken_at))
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

/// One snapshot in memory, with the length of its JSON.
struct Kept {
    snapshot: Snapshot,
    bytes: usize,
}

/// The snapshots in memory, and the sum of their JSON lengths.
#[derive(Default)]
struct Memory {
    map: HashMap<String, Kept>,
    bytes: usize,
}

impl Memory {
    fn get(&self, key: &str) -> Option<&Snapshot> {
        self.map.get(key).map(|k| &k.snapshot)
    }

    fn remove(&mut self, key: &str) {
        if let Some(old) = self.map.remove(key) {
            self.bytes -= old.bytes;
        }
    }

    /// Keep `snapshot` (`bytes` of JSON) under `key`, first dropping others
    /// until both caps hold: a page's read before a provisional or final
    /// one, the oldest first within a kind.
    fn insert(&mut self, key: String, snapshot: Snapshot, bytes: usize) {
        self.remove(&key);
        while !self.map.is_empty()
            && (self.map.len() >= MAX_IN_MEMORY || self.bytes + bytes > MAX_IN_MEMORY_BYTES)
        {
            let Some(victim) = self
                .map
                .iter()
                .min_by_key(|(_, k)| (k.snapshot.rank() > 0, k.snapshot.taken_at))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&victim);
        }
        self.bytes += bytes;
        self.map.insert(key, Kept { snapshot, bytes });
    }
}

/// A provisional snapshot kept under a wait's keys, with what each key held
/// before it, from [`Snapshots::put_provisional`]. Settle it with
/// [`Snapshots::promote`] or [`Snapshots::discard`].
#[derive(Debug)]
pub struct Provisional {
    keys: Vec<String>,
    before: Vec<Option<Snapshot>>,
    snapshot: Snapshot,
}

/// The store. Cheap to clone; clones share it.
#[derive(Clone, Default)]
pub struct Snapshots {
    memory: Arc<Mutex<Memory>>,
    /// Held while a file is written or removed, so two writes of one key
    /// land in the order of the memory map they copy. An async lock: it is
    /// held across the file call.
    files: Arc<tokio::sync::Mutex<()>>,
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
    pub async fn open(data_dir: Option<&Path>) -> Self {
        let Some(data_dir) = data_dir else {
            return Self::in_memory();
        };
        let dir = data_dir.join("snapshots");
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!(dir = %dir.display(), error = %e, "rollouts: snapshots kept in memory only");
            return Self::in_memory();
        }
        let store = Self {
            dir: Some(dir),
            ..Self::default()
        };
        let pruning = store.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || pruning.prune()).await {
            tracing::warn!(error = %e, "rollouts: snapshot files not pruned");
        }
        store
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn file(&self, key: &str) -> Option<PathBuf> {
        let digest = Sha256::digest(key.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        self.dir.as_ref().map(|d| d.join(format!("{name}.json")))
    }

    /// May `snapshot` replace what is kept under `key`? Memory answers when
    /// it holds the key; otherwise the key's file does.
    async fn may_replace(&self, key: &str, snapshot: &Snapshot) -> bool {
        let in_memory = self.lock().get(key).map(|kept| replaces(snapshot, kept));
        match in_memory {
            Some(may) => may,
            None => self
                .read_file(key)
                .await
                .is_none_or(|(on_disk, _)| replaces(snapshot, &on_disk)),
        }
    }

    /// Keep `snapshot` under each of `keys`, unless what is kept there may
    /// not be replaced by it ([`Snapshot`]'s kinds).
    pub async fn put(&self, keys: &[String], snapshot: &Snapshot) {
        let bytes = match serde_json::to_vec(snapshot) {
            Ok(json) => json.len(),
            Err(e) => {
                tracing::warn!(error = %e, "rollouts: snapshot not kept");
                return;
            }
        };
        for key in keys {
            if !self.may_replace(key, snapshot).await {
                continue;
            }
            let write = {
                let mut memory = self.lock();
                // (kept since the check above and not replaceable, the same
                // view of the same kind read again)
                let (skip, same) = match memory.get(key) {
                    Some(kept) => (
                        !replaces(snapshot, kept),
                        kept.rank() == snapshot.rank() && kept.view == snapshot.view,
                    ),
                    None => (false, false),
                };
                if skip {
                    false
                } else if same {
                    // Only its time moves, and the file is not written
                    // again for it.
                    if let Some(kept) = memory.map.get_mut(key) {
                        kept.snapshot.taken_at = snapshot.taken_at;
                    }
                    false
                } else {
                    memory.insert(key.clone(), snapshot.clone(), bytes);
                    true
                }
            };
            if write {
                self.write_file(key, snapshot).await;
            }
        }
    }

    /// Keep `snapshot`, built from the read that decided a gate's answer,
    /// as provisional under each of `keys`, before the answer is sent. Its
    /// file is written when this returns.
    pub async fn put_provisional(&self, keys: &[String], mut snapshot: Snapshot) -> Provisional {
        snapshot.is_final = false;
        snapshot.provisional = true;
        let mut before = Vec::with_capacity(keys.len());
        for key in keys {
            before.push(self.get(key).await);
        }
        self.put(keys, &snapshot).await;
        Provisional {
            keys: keys.to_vec(),
            before,
            snapshot,
        }
    }

    /// The gate API accepted the answer: keep the provisional snapshot as
    /// final.
    pub async fn promote(&self, provisional: Provisional) {
        let mut snapshot = provisional.snapshot;
        snapshot.provisional = false;
        snapshot.is_final = true;
        self.put(&provisional.keys, &snapshot).await;
    }

    /// The gate API refused the answer: each key that still holds the
    /// provisional snapshot gets back what it held before, or nothing.
    pub async fn discard(&self, provisional: Provisional) {
        for (key, before) in provisional.keys.iter().zip(provisional.before) {
            let _writing = self.files.lock().await;
            let in_memory = self.lock().get(key).map(|kept| kept.provisional);
            let holds_it = match in_memory {
                Some(is_provisional) => is_provisional,
                None => self
                    .read_file(key)
                    .await
                    .is_some_and(|(on_disk, _)| on_disk.provisional),
            };
            if !holds_it {
                continue;
            }
            match before {
                Some(before) => {
                    let bytes = serde_json::to_vec(&before).map(|j| j.len()).unwrap_or(0);
                    self.lock().insert(key.clone(), before.clone(), bytes);
                    self.write_locked(key, &before).await;
                }
                None => {
                    self.lock().remove(key);
                    if let Some(path) = self.file(key) {
                        match tokio::fs::remove_file(&path).await {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => {
                                tracing::warn!(file = %path.display(), error = %e, "rollouts: snapshot not removed")
                            }
                        }
                    }
                }
            }
        }
    }

    /// The snapshot kept for `key`, from memory or disk.
    pub async fn get(&self, key: &str) -> Option<Snapshot> {
        let in_memory = self.lock().get(key).cloned();
        if in_memory.is_some() {
            return in_memory;
        }
        let (s, bytes) = self.read_file(key).await?;
        let mut memory = self.lock();
        // A put since the read wins: it is the newer one.
        if let Some(kept) = memory.get(key) {
            return Some(kept.clone());
        }
        memory.insert(key.to_string(), s.clone(), bytes);
        Some(s)
    }

    /// The snapshot in `key`'s file, with the file's length.
    async fn read_file(&self, key: &str) -> Option<(Snapshot, usize)> {
        let bytes = tokio::fs::read(self.file(key)?).await.ok()?;
        let s = serde_json::from_slice(&bytes).ok()?;
        Some((s, bytes.len()))
    }

    /// Write what memory holds for `key`, or `put` when memory has dropped
    /// it since (unless the file holds one `put` may not replace).
    async fn write_file(&self, key: &str, put: &Snapshot) {
        if self.dir.is_none() {
            return;
        }
        let _writing = self.files.lock().await;
        let in_memory = self.lock().get(key).cloned();
        let snapshot = match in_memory {
            Some(s) => s,
            None => {
                let on_disk = self.read_file(key).await;
                if on_disk.is_some_and(|(kept, _)| !replaces(put, &kept)) {
                    return;
                }
                put.clone()
            }
        };
        self.write_locked(key, &snapshot).await;
    }

    /// Write `snapshot` to `key`'s file by a temporary file and a rename,
    /// so a crash leaves the old file or the new one, never half of one.
    /// The caller holds the file lock.
    async fn write_locked(&self, key: &str, snapshot: &Snapshot) {
        let Some(path) = self.file(key) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        let written = match serde_json::to_vec(snapshot) {
            Ok(bytes) => match tokio::fs::write(&tmp, bytes).await {
                Ok(()) => tokio::fs::rename(&tmp, &path).await,
                Err(e) => Err(e),
            },
            Err(e) => Err(std::io::Error::other(e)),
        };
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
            provisional: false,
            outcome: None,
            view: crate::view::rollout_view(&r, "web:1", &[], &[]),
        }
    }

    fn final_snapshot(taken_at: i64) -> Snapshot {
        Snapshot {
            is_final: true,
            outcome: Some("passed".into()),
            ..snapshot(taken_at)
        }
    }

    #[tokio::test]
    async fn memory_holds_at_most_its_cap_through_put_and_get() {
        let dir = std::env::temp_dir().join(format!(
            "scarab-rollouts-snapshot-cap-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let disk = Snapshots::open(Some(&dir)).await;
        disk.put(&["on-disk".to_string()], &snapshot(0)).await;

        let store = Snapshots::open(Some(&dir)).await;
        for i in 0..MAX_IN_MEMORY {
            store
                .lock()
                .insert(format!("k{i}"), snapshot(i as i64 + 1), 1);
        }
        store
            .put(&["one-more".to_string()], &snapshot(10_000))
            .await;
        assert_eq!(store.lock().map.len(), MAX_IN_MEMORY);
        assert!(store.get("on-disk").await.is_some(), "read from its file");
        assert_eq!(store.lock().map.len(), MAX_IN_MEMORY);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_final_snapshot_is_dropped_from_memory_only_when_no_other_is_left() {
        let mut memory = Memory::default();
        // Finals older than the one page's read: oldest-first alone would
        // drop a final.
        for i in 0..MAX_IN_MEMORY - 1 {
            memory.insert(format!("final-{i}"), final_snapshot(i as i64), 1);
        }
        memory.insert("read".into(), snapshot(1_000_000), 1);
        memory.insert("one-more".into(), final_snapshot(1_000_001), 1);
        assert_eq!(memory.map.len(), MAX_IN_MEMORY);
        assert!(memory.get("read").is_none(), "the page's read went first");
        assert!(memory.get("final-0").is_some(), "the oldest final stays");

        // Only finals left: the oldest of them goes.
        memory.insert("another".into(), final_snapshot(2_000_000), 1);
        assert!(memory.get("final-0").is_none());
        assert_eq!(memory.map.len(), MAX_IN_MEMORY);
    }

    #[test]
    fn memory_holds_at_most_its_bytes() {
        let mut memory = Memory::default();
        let quarter = MAX_IN_MEMORY_BYTES / 4;
        for i in 0..5 {
            memory.insert(format!("k{i}"), snapshot(i), quarter);
        }
        assert_eq!(memory.map.len(), 4, "a fifth quarter does not fit");
        assert!(memory.get("k0").is_none(), "the oldest went");
        assert_eq!(memory.bytes, 4 * quarter);
        // One snapshot over the cap on its own is still kept.
        memory.insert("big".into(), snapshot(9), MAX_IN_MEMORY_BYTES + 1);
        assert_eq!(memory.map.len(), 1);
        assert_eq!(memory.bytes, MAX_IN_MEMORY_BYTES + 1);
        memory.remove("big");
        assert_eq!(memory.bytes, 0);
    }

    #[tokio::test]
    async fn a_put_counts_the_length_of_its_json() {
        let store = Snapshots::in_memory();
        let snap = snapshot(1);
        store.put(&["a".to_string(), "b".to_string()], &snap).await;
        let json = serde_json::to_vec(&snap).unwrap().len();
        assert_eq!(store.lock().bytes, 2 * json);
        // A newer view under one key replaces its count.
        let mut later = snapshot(2);
        later.view.phase = "Healthy".into();
        store.put(&["a".to_string()], &later).await;
        let later_json = serde_json::to_vec(&later).unwrap().len();
        assert_eq!(store.lock().bytes, json + later_json);
    }
}

//! Snapshots outlive a restart when the installation has a volume, a final
//! one is never replaced by a later read, a provisional one is kept until
//! the answer is known, and old files are removed.

use scarab_plugin_argo_rollouts::kube::Rollout;
use scarab_plugin_argo_rollouts::snapshots::{wait_key, Snapshot, Snapshots, DISK_RETENTION};
use scarab_plugin_argo_rollouts::view::rollout_view;

fn view(weight_step: i64) -> scarab_plugin_argo_rollouts::view::RolloutView {
    let mut raw: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/kube/rollout-canary.json")).unwrap();
    raw["status"]["currentStepIndex"] = serde_json::json!(weight_step);
    let r: Rollout = serde_json::from_value(raw).unwrap();
    rollout_view(&r, "ghcr.io/acme/payments-api:9f3c2e1", &[], &[])
}

/// A directory of its own for each call. The tests run in parallel in one
/// process, and the clock alone can give two of them the same name (macOS
/// counts in microseconds), so a counter is part of the name too.
fn temp_dir() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "scarab-rollouts-snapshots-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn a_snapshot_on_disk_is_read_back_after_a_restart() {
    let dir = temp_dir();
    let key = wait_key("run-1", "canary", "attempt/../1");
    let snap = Snapshot {
        taken_at: 1,
        is_final: true,
        provisional: false,
        outcome: Some("passed".into()),
        view: view(8),
    };
    Snapshots::open(Some(&dir))
        .await
        .put(std::slice::from_ref(&key), &snap)
        .await;
    let files: Vec<_> = std::fs::read_dir(dir.join("snapshots")).unwrap().collect();
    assert_eq!(files.len(), 1, "one file, inside the directory");

    let restarted = Snapshots::open(Some(&dir)).await;
    assert_eq!(restarted.get(&key).await, Some(snap));
    assert_eq!(
        restarted
            .get(&wait_key("run-1", "canary", "attempt-2"))
            .await,
        None
    );
}

#[tokio::test]
async fn a_final_snapshot_is_never_replaced_by_a_later_read() {
    let dir = temp_dir();
    let key = wait_key("run-1", "canary", "attempt-1");
    let store = Snapshots::open(Some(&dir)).await;
    let first = Snapshot {
        taken_at: 1,
        is_final: false,
        provisional: false,
        outcome: None,
        view: view(2),
    };
    store.put(std::slice::from_ref(&key), &first).await;
    let last = Snapshot {
        taken_at: 2,
        is_final: true,
        provisional: false,
        outcome: Some("failed".into()),
        view: view(3),
    };
    store.put(std::slice::from_ref(&key), &last).await;
    let later = Snapshot {
        taken_at: 3,
        is_final: false,
        provisional: false,
        outcome: None,
        view: view(5),
    };
    store.put(std::slice::from_ref(&key), &later).await;
    assert_eq!(store.get(&key).await, Some(last.clone()));
    // Nor by one read through a store that has not seen it in memory.
    let other = Snapshots::open(Some(&dir)).await;
    other.put(std::slice::from_ref(&key), &later).await;
    assert_eq!(other.get(&key).await, Some(last));
}

#[tokio::test]
async fn a_file_is_named_by_the_hash_of_its_key_and_removed_past_retention() {
    let dir = temp_dir();
    let store = Snapshots::open(Some(&dir)).await;
    // A key far longer than a file name may be.
    let key = wait_key(&"r".repeat(300), "canary", &"a".repeat(300));
    let snap = Snapshot {
        taken_at: 1,
        is_final: true,
        provisional: false,
        outcome: Some("passed".into()),
        view: view(8),
    };
    store.put(std::slice::from_ref(&key), &snap).await;
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(dir.join("snapshots"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let name = files[0].file_name().unwrap().to_str().unwrap().to_string();
    let stem = name.strip_suffix(".json").expect("a .json file");
    assert_eq!(stem.len(), 64, "{name}");
    assert!(stem.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");

    let old = std::time::SystemTime::now() - (DISK_RETENTION + std::time::Duration::from_secs(60));
    std::fs::File::options()
        .write(true)
        .open(&files[0])
        .unwrap()
        .set_modified(old)
        .unwrap();
    store.prune();
    assert!(!files[0].exists(), "removed past its retention");
}

fn read(taken_at: i64, step: i64) -> Snapshot {
    Snapshot {
        taken_at,
        is_final: false,
        provisional: false,
        outcome: None,
        view: view(step),
    }
}

#[tokio::test]
async fn a_provisional_snapshot_is_kept_until_the_answer_is_known() {
    let dir = temp_dir();
    let key = wait_key("run-1", "canary", "attempt-1");
    let store = Snapshots::open(Some(&dir)).await;
    store.put(std::slice::from_ref(&key), &read(1, 2)).await;

    let decided = Snapshot {
        outcome: Some("failed".into()),
        ..read(2, 3)
    };
    let provisional = store
        .put_provisional(std::slice::from_ref(&key), decided.clone())
        .await;
    let kept = store.get(&key).await.unwrap();
    assert!(kept.provisional && !kept.is_final, "{kept:?}");
    assert_eq!(kept.view, decided.view);
    // A page's read while the answer is out does not replace it.
    store.put(std::slice::from_ref(&key), &read(3, 5)).await;
    assert_eq!(store.get(&key).await.unwrap().view, decided.view);
    // On disk before the answer is sent: a restart now still has it.
    let restarted = Snapshots::open(Some(&dir)).await;
    assert_eq!(restarted.get(&key).await, Some(kept));

    store.promote(provisional).await;
    let promoted = store.get(&key).await.unwrap();
    assert!(promoted.is_final && !promoted.provisional, "{promoted:?}");
    assert_eq!(promoted.outcome.as_deref(), Some("failed"));
    assert_eq!(promoted.view, decided.view);
    let restarted = Snapshots::open(Some(&dir)).await;
    assert_eq!(restarted.get(&key).await, Some(promoted));
}

#[tokio::test]
async fn a_refused_answer_puts_back_what_the_wait_held() {
    let dir = temp_dir();
    let key = wait_key("run-1", "canary", "attempt-1");
    let store = Snapshots::open(Some(&dir)).await;
    let page = read(1, 2);
    store.put(std::slice::from_ref(&key), &page).await;
    let provisional = store
        .put_provisional(std::slice::from_ref(&key), read(2, 3))
        .await;
    store.discard(provisional).await;
    assert_eq!(store.get(&key).await, Some(page.clone()));
    let restarted = Snapshots::open(Some(&dir)).await;
    assert_eq!(restarted.get(&key).await, Some(page), "and on disk");

    // A wait that held nothing holds nothing again, on disk too.
    let empty = wait_key("run-1", "canary", "attempt-2");
    let provisional = store
        .put_provisional(std::slice::from_ref(&empty), read(4, 3))
        .await;
    store.discard(provisional).await;
    assert_eq!(store.get(&empty).await, None);
    assert_eq!(
        Snapshots::open(Some(&dir)).await.get(&empty).await,
        None,
        "its file is removed"
    );
}

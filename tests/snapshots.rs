//! Snapshots outlive a restart when the installation has a volume, a final
//! one is never replaced by a later read, and old files are removed.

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

fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "scarab-rollouts-snapshots-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_snapshot_on_disk_is_read_back_after_a_restart() {
    let dir = temp_dir();
    let key = wait_key("run-1", "canary", "attempt/../1");
    let snap = Snapshot {
        taken_at: 1,
        is_final: true,
        outcome: Some("passed".into()),
        view: view(8),
    };
    Snapshots::open(Some(&dir)).put(std::slice::from_ref(&key), &snap);
    let files: Vec<_> = std::fs::read_dir(dir.join("snapshots")).unwrap().collect();
    assert_eq!(files.len(), 1, "one file, inside the directory");

    let restarted = Snapshots::open(Some(&dir));
    assert_eq!(restarted.get(&key), Some(snap));
    assert_eq!(
        restarted.get(&wait_key("run-1", "canary", "attempt-2")),
        None
    );
}

#[test]
fn a_final_snapshot_is_never_replaced_by_a_later_read() {
    let dir = temp_dir();
    let key = wait_key("run-1", "canary", "attempt-1");
    let store = Snapshots::open(Some(&dir));
    let first = Snapshot {
        taken_at: 1,
        is_final: false,
        outcome: None,
        view: view(2),
    };
    store.put(std::slice::from_ref(&key), &first);
    let last = Snapshot {
        taken_at: 2,
        is_final: true,
        outcome: Some("failed".into()),
        view: view(3),
    };
    store.put(std::slice::from_ref(&key), &last);
    let later = Snapshot {
        taken_at: 3,
        is_final: false,
        outcome: None,
        view: view(5),
    };
    store.put(std::slice::from_ref(&key), &later);
    assert_eq!(store.get(&key), Some(last.clone()));
    // Nor by one read through a store that has not seen it in memory.
    let other = Snapshots::open(Some(&dir));
    other.put(std::slice::from_ref(&key), &later);
    assert_eq!(other.get(&key), Some(last));
}

#[test]
fn a_file_is_named_by_the_hash_of_its_key_and_removed_past_retention() {
    let dir = temp_dir();
    let store = Snapshots::open(Some(&dir));
    // A key far longer than a file name may be.
    let key = wait_key(&"r".repeat(300), "canary", &"a".repeat(300));
    let snap = Snapshot {
        taken_at: 1,
        is_final: true,
        outcome: Some("passed".into()),
        view: view(8),
    };
    store.put(std::slice::from_ref(&key), &snap);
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

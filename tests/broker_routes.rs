//! What the plugin asks of the broker, observed: a check, gate passes and
//! the page's data reads run against the fake broker
//! (`tests/support/fake_broker.rs`), which records every request whatever
//! its route. Each request must be a route of `fixtures/broker_routes.json`,
//! and each route there must be used. Every read through the proxy must be
//! one `manifest.json`'s read rules admit: the fake applies them with core's
//! own matcher and records each refusal.

mod support;

use std::collections::BTreeSet;

use serde_json::{json, Value};

use scarab_plugin_argo_rollouts::standby;
use support::fake_broker::{pending_gate, Seen};
use support::fake_kube::set;
use support::world::*;

/// The fixture's routes: `(method, path template)`.
fn routes() -> Vec<(String, String)> {
    let v: Value = serde_json::from_str(include_str!("fixtures/broker_routes.json")).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["method"].as_str().unwrap().to_string(),
                r["path"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Does `path` fill `template`? A `{name}` segment takes one non-empty
/// segment; a last `{*name}` segment takes one or more.
fn fills(template: &str, path: &str) -> bool {
    let t: Vec<&str> = template.split('/').collect();
    let p: Vec<&str> = path.split('/').collect();
    if t.last().is_some_and(|s| s.starts_with("{*")) {
        let fixed = t.len() - 1;
        return p.len() > fixed
            && p[fixed..].iter().all(|s| !s.is_empty())
            && segments_fill(&t[..fixed], &p[..fixed]);
    }
    t.len() == p.len() && segments_fill(&t, &p)
}

fn segments_fill(t: &[&str], p: &[&str]) -> bool {
    t.iter()
        .zip(p)
        .all(|(t, p)| (t.starts_with('{') && !p.is_empty()) || t == p)
}

/// The fixture route a request the broker saw is.
fn route_of(seen: &Seen) -> (String, String) {
    routes()
        .into_iter()
        .find(|(m, t)| *m == seen.method && fills(t, &seen.path))
        .unwrap_or_else(|| {
            panic!(
                "{} {} is not a route of fixtures/broker_routes.json",
                seen.method, seen.path
            )
        })
}

#[test]
fn the_route_matcher_reads_core_route_syntax() {
    assert!(fills(
        "/v1/runs/{id}/gates/{step}/release",
        "/v1/runs/r1/gates/live/release"
    ));
    assert!(!fills(
        "/v1/runs/{id}/gates/{step}/release",
        "/v1/runs/r1/gates//release"
    ));
    assert!(!fills(
        "/v1/runs/{id}/gates/{step}/release",
        "/v1/runs/r1/gates/a/b/release"
    ));
    let proxy = "/_scarab/plugin/v1/connections/kubernetes/{*rest}";
    assert!(fills(
        proxy,
        "/_scarab/plugin/v1/connections/kubernetes/version"
    ));
    assert!(!fills(proxy, "/_scarab/plugin/v1/connections/kubernetes"));
    assert!(!fills(
        proxy,
        "/_scarab/plugin/v1/connections/other/version"
    ));
}

#[tokio::test]
async fn every_call_of_a_check_a_gate_pass_and_a_page_read_is_a_route_and_a_read_rule() {
    let w = World::new().await;
    // One Rollout mid-canary (read for the page and noted), one finished at
    // the image (passed), one aborted (failed), and one blue-green.
    w.kube.put_rollout(canary());
    let mut done = healthy_new();
    set(&mut done, "/metadata/name", json!("payments-web"));
    w.kube.put_rollout(done);
    let mut gone = aborted();
    set(&mut gone, "/metadata/name", json!("payments-batch"));
    w.kube.put_rollout(gone);
    let mut bg = canary();
    set(&mut bg, "/metadata/name", json!("payments-admin"));
    set(
        &mut bg,
        "/spec/strategy",
        json!({ "blueGreen": { "activeService": "a" } }),
    );
    set(
        &mut bg,
        "/status/blueGreen",
        json!({ "activeSelector": "5d7f9c8b6f", "previewSelector": "7c9e1a5b4d", "prePromotionAnalysisRunStatus": { "name": "payments-admin-pre", "status": "Running" } }),
    );
    w.kube.put_rollout(bg);
    let inputs = |name: &str| json!({ "namespace": NS, "rollout": name, "image": IMAGE });
    // The passed Rollout's ReplicaSets are owned by `payments-api` in the
    // fixture: give `payments-web` its own.
    let mut sets = support::fake_kube::fixture("replicasets.json");
    for i in 0..3 {
        let mut rs = sets["items"][i].clone();
        set(
            &mut rs,
            "/metadata/ownerReferences/0/name",
            json!("payments-web"),
        );
        sets["items"].as_array_mut().unwrap().push(rs);
    }
    w.kube.put_replica_sets(sets);
    w.fb.lock().pending = vec![
        pending_gate(RUN, "canary-api", "canary-api", "a1", inputs(NAME)),
        pending_gate(
            RUN,
            "canary-web",
            "canary-web",
            "a2",
            inputs("payments-web"),
        ),
        pending_gate(
            RUN,
            "canary-batch",
            "canary-batch",
            "a3",
            inputs("payments-batch"),
        ),
        pending_gate(
            RUN,
            "canary-admin",
            "canary-admin",
            "a4",
            inputs("payments-admin"),
        ),
    ];

    standby::check(&w.broker).await.expect("a passing check");
    let report = standby::gates_once(&w.broker, &w.api, &w.snapshots)
        .await
        .unwrap();
    assert_eq!(report.released, [format!("{RUN}/canary-web")], "{report:?}");
    assert_eq!(report.failed, [format!("{RUN}/canary-batch")], "{report:?}");
    assert_eq!(report.waiting.len(), 2, "{report:?}");
    for name in [NAME, "payments-admin"] {
        let mut ctx = context("open");
        ctx["gate"]["inputs"] = inputs(name);
        let (status, body) = w.data(Some(&ctx)).await;
        assert_eq!(status.as_u16(), 200, "{body}");
        assert!(body["error"].is_null(), "{body}");
    }

    let refused = w.fb.lock().refused.clone();
    assert!(
        refused.is_empty(),
        "reads outside manifest.json: {refused:?}"
    );
    let proxied: BTreeSet<String> =
        w.fb.proxied_paths()
            .into_iter()
            .map(|p| p.split('?').next().unwrap().to_string())
            .collect();
    for read in [
        "/version",
        "/apis/argoproj.io/v1alpha1/namespaces/payments/rollouts/payments-api",
        "/apis/argoproj.io/v1alpha1/namespaces/payments/analysisruns",
        "/apis/argoproj.io/v1alpha1/namespaces/payments/analysisruns/payments-admin-pre",
        "/apis/apps/v1/namespaces/payments/replicasets",
    ] {
        assert!(proxied.contains(read), "{read} not read: {proxied:?}");
    }
    assert_eq!(
        w.kube.lock().unauthorized,
        0,
        "the broker's token, every read"
    );

    let seen = w.fb.lock().requests.clone();
    let used: BTreeSet<(String, String)> = seen.iter().map(route_of).collect();
    let listed: BTreeSet<(String, String)> = routes().into_iter().collect();
    assert_eq!(used, listed, "every route of the fixture is used");
}

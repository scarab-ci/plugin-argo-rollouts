//! The `wait-rollout` gate pass against the fake broker
//! (`tests/support/fake_broker.rs`) in front of the fake Kubernetes API:
//! what the plugin answers, and notes, as the Rollout moves.

mod support;

use serde_json::json;

use scarab_plugin_argo_rollouts::snapshots::wait_key;
use support::fake_kube::set;
use support::world::*;

#[tokio::test]
async fn it_passes_when_the_new_revision_is_stable_and_healthy() {
    let w = World::new().await;
    w.kube.put_rollout(healthy_new());
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.released, [format!("{RUN}/{STEP}")], "{report:?}");
    let answers = w.answers();
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].0, STEP);
    assert_eq!(
        answers[0].1,
        json!({ "attempt": ATTEMPT, "passed": true, "outputs": { "revision": "14" } })
    );
    assert!(w.notes().is_empty(), "a pass posts no note");
}

#[tokio::test]
async fn it_waits_while_the_earlier_revision_is_healthy() {
    let w = World::new().await;
    w.kube.put_rollout(old_healthy());
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.waiting, [format!("{RUN}/{STEP}")], "{report:?}");
    assert!(
        w.answers().is_empty(),
        "Healthy at revision 13 is not a pass"
    );
    assert_eq!(
        w.notes(),
        [format!(
            "waiting for Rollout `{NS}/{NAME}` to carry `{IMAGE}`; its pod template has \
             `ghcr.io/acme/payments-api:b81d0a2`, `ghcr.io/acme/payments-migrate:b81d0a2` (revision 13)"
        )]
    );

    // The same reason next pass: no second note.
    w.pass().await;
    assert_eq!(w.notes().len(), 1);
}

#[tokio::test]
async fn it_waits_while_the_status_still_describes_the_earlier_template() {
    let w = World::new().await;
    // New template, old status: Healthy, the old hash, a leftover abort.
    w.kube.put_rollout(stale());
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.waiting.len(), 1, "{report:?}");
    assert!(
        w.answers().is_empty(),
        "neither a pass nor a fail on old status"
    );
    assert_eq!(
        w.notes(),
        [format!(
            "waiting for Argo Rollouts to read the new pod template of `{NS}/{NAME}`"
        )]
    );
}

#[tokio::test]
async fn it_waits_when_the_stable_replica_set_does_not_run_the_image() {
    let w = World::new().await;
    let mut r = healthy_new();
    // Healthy, stable = current, but the hash names revision 13's ReplicaSet.
    set(&mut r, "/status/currentPodHash", json!("5d7f9c8b6f"));
    set(&mut r, "/status/stableRS", json!("5d7f9c8b6f"));
    w.kube.put_rollout(r);
    w.wait();

    w.pass().await;
    assert!(w.answers().is_empty());
    assert_eq!(
        w.notes(),
        [format!(
            "Healthy, but the stable ReplicaSet of `{NS}/{NAME}` does not run `{IMAGE}` yet"
        )]
    );
}

#[tokio::test]
async fn it_fails_with_argos_message_when_the_rollout_is_aborted() {
    let w = World::new().await;
    w.kube.put_rollout(aborted());
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.failed, [format!("{RUN}/{STEP}")], "{report:?}");
    assert_eq!(
        w.answers()[0].1,
        json!({
            "attempt": ATTEMPT,
            "passed": false,
            "reason": format!("Rollout `{NS}/{NAME}` was aborted: {ABORT_MESSAGE}"),
        })
    );
}

#[tokio::test]
async fn it_fails_with_argos_message_when_the_rollout_is_degraded() {
    let w = World::new().await;
    w.kube.put_rollout(degraded());
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(
        w.answers()[0].1["reason"],
        format!("Rollout `{NS}/{NAME}` is Degraded: {DEGRADED_MESSAGE}")
    );
}

#[tokio::test]
async fn the_note_names_the_step_the_weight_and_the_analysis() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    w.wait();

    w.pass().await;
    assert_eq!(w.notes(), ["step 4/8 · 20% · analysis running"]);

    // Paused at the step-5 pause that waits for a person.
    let mut r = canary();
    set(&mut r, "/status/currentStepIndex", json!(4));
    set(
        &mut r,
        "/status/pauseConditions",
        json!([{ "reason": "CanaryPauseStep", "startTime": "2026-12-04T10:07:00Z" }]),
    );
    set(&mut r, "/status/phase", json!("Paused"));
    set(
        &mut r,
        "/status/canary/currentStepAnalysisRunStatus/status",
        json!("Successful"),
    );
    w.kube.put_rollout(r);
    w.pass().await;
    assert_eq!(
        w.notes().last().unwrap(),
        "step 5/8 · 20% · paused until promoted"
    );

    // With traffic routing, the router's weight.
    let mut r = canary();
    set(&mut r, "/status/currentStepIndex", json!(6));
    set(
        &mut r,
        "/status/canary/currentStepAnalysisRunStatus",
        json!(null),
    );
    set(
        &mut r,
        "/status/canary/weights",
        json!({
            "canary": { "weight": 48, "podTemplateHash": "7c9e1a5b4d" },
            "stable": { "weight": 52, "podTemplateHash": "5d7f9c8b6f" }
        }),
    );
    set(
        &mut r,
        "/status/pauseConditions",
        json!([{ "reason": "CanaryPauseStep", "startTime": "2026-12-04T10:09:00Z" }]),
    );
    w.kube.put_rollout(r);
    w.pass().await;
    assert_eq!(w.notes().last().unwrap(), "step 7/8 · 48% · paused 300s");
}

#[tokio::test]
async fn a_blue_green_note_names_active_and_preview() {
    let w = World::new().await;
    let mut r = canary();
    set(
        &mut r,
        "/spec/strategy",
        json!({ "blueGreen": { "activeService": "payments-api", "previewService": "payments-api-preview", "autoPromotionEnabled": false } }),
    );
    set(&mut r, "/status/canary", json!({}));
    set(
        &mut r,
        "/status/blueGreen",
        json!({ "activeSelector": "5d7f9c8b6f", "previewSelector": "7c9e1a5b4d" }),
    );
    set(&mut r, "/status/phase", json!("Paused"));
    set(
        &mut r,
        "/status/pauseConditions",
        json!([{ "reason": "BlueGreenPause", "startTime": "2026-12-04T10:07:00Z" }]),
    );
    w.kube.put_rollout(r);
    w.wait();

    w.pass().await;
    assert_eq!(
        w.notes(),
        ["blue-green · active 5d7f9c8b6f · preview 7c9e1a5b4d · paused until promoted"]
    );
}

#[tokio::test]
async fn inputs_that_name_no_rollout_fail_at_once_without_a_read() {
    let w = World::new().await;
    w.wait_with(json!({ "namespace": "..", "rollout": NAME, "image": IMAGE }));

    let report = w.pass().await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(
        w.answers()[0].1["reason"],
        "`namespace` \"..\" is not a Kubernetes namespace name"
    );
    assert!(w.fb.proxied_paths().is_empty());
}

#[tokio::test]
async fn an_answer_keeps_a_final_snapshot_of_the_read_that_decided_it() {
    let w = World::new().await;
    w.kube.put_rollout(healthy_new());
    w.wait();
    w.pass().await;

    let snap = w
        .snapshots
        .get(&wait_key(RUN, STEP, ATTEMPT))
        .expect("a snapshot for the wait");
    assert!(snap.is_final);
    assert_eq!(snap.outcome.as_deref(), Some("passed"));
    assert_eq!(snap.view.revision.as_deref(), Some("14"));
    assert_eq!(snap.view.weight, 100);
    assert_eq!(snap.view.analysis_runs.len(), 1, "only its own AnalysisRun");
    assert_eq!(snap.view.analysis_runs[0].metrics.len(), 2);
}

#[tokio::test]
async fn an_unreadable_rollout_is_tried_again_and_not_answered() {
    let w = World::new().await;
    w.wait(); // no Rollout in the fake: 404

    let report = w.pass().await;
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(w.answers().is_empty());
}

//! The `wait-rollout` gate pass against the fake broker
//! (`tests/support/fake_broker.rs`) in front of the fake Kubernetes API:
//! what the plugin answers, and notes, as the Rollout moves.

mod support;

use serde_json::json;

use std::time::Duration;

use scarab_plugin_argo_rollouts::config::Namespaces;
use scarab_plugin_argo_rollouts::gate::INVALID_SPEC_GRACE;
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
async fn it_waits_while_the_rollout_is_degraded_without_an_abort() {
    let w = World::new().await;
    // Past its progress deadline: Argo can still recover it.
    w.kube.put_rollout(degraded());
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.waiting.len(), 1, "{report:?}");
    assert!(w.answers().is_empty(), "Degraded alone is not a fail");
    assert_eq!(
        w.notes(),
        [format!(
            "waiting for Rollout `{NS}/{NAME}` to recover from Degraded: {DEGRADED_MESSAGE}"
        )]
    );

    // It recovers and finishes at the image: a pass.
    w.kube.put_rollout(healthy_new());
    let report = w.pass().await;
    assert_eq!(report.released.len(), 1, "{report:?}");
}

#[tokio::test]
async fn it_fails_when_argo_reports_the_spec_invalid() {
    let w = World::new().await;
    let mut r = degraded();
    set(
        &mut r,
        "/status/message",
        json!("InvalidSpec: the spec is invalid"),
    );
    set(
        &mut r,
        "/status/conditions",
        json!([{
            "type": "InvalidSpec",
            "status": "True",
            "reason": "InvalidSpec",
            "message": "The Rollout \"payments-api\" is invalid: spec.strategy.canary.steps[1].pause.duration: Invalid value"
        }]),
    );
    w.kube.put_rollout(r);
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(
        w.answers()[0].1["reason"],
        format!(
            "Rollout `{NS}/{NAME}` has an invalid spec: The Rollout \"payments-api\" is invalid: \
             spec.strategy.canary.steps[1].pause.duration: Invalid value"
        )
    );
}

/// Revision 14's template with a status Argo has not written for it (it
/// describes generation 13), and an `InvalidSpec` condition.
fn invalid_unread(generation: i64) -> serde_json::Value {
    let mut r = canary();
    set(&mut r, "/metadata/generation", json!(generation));
    set(&mut r, "/status/observedGeneration", json!("13"));
    set(
        &mut r,
        "/status/conditions",
        json!([{
            "type": "InvalidSpec",
            "status": "True",
            "reason": "InvalidSpec",
            "message": "The Rollout \"payments-api\" is invalid: spec.strategy.canary.steps[1].pause.duration: Invalid value"
        }]),
    );
    r
}

#[tokio::test]
async fn an_invalid_spec_argo_has_not_read_fails_once_it_has_held_for_the_grace() {
    let w = World::new().await;
    w.kube.put_rollout(invalid_unread(14));
    w.wait();

    let first = w.pass().await;
    assert_eq!(first.waiting.len(), 1, "{first:?}");
    assert_eq!(
        w.notes(),
        [format!(
            "waiting for Argo Rollouts to read the new pod template of `{NS}/{NAME}`; \
             it reports the spec invalid"
        )]
    );
    // A slow controller: the condition may be the earlier generation's.
    w.advance(INVALID_SPEC_GRACE - Duration::from_secs(1));
    let report = w.pass().await;
    assert_eq!(report.waiting.len(), 1, "{report:?}");
    assert!(w.answers().is_empty(), "not before the grace has passed");

    w.advance(Duration::from_secs(1));
    let report = w.pass().await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(
        w.answers()[0].1["reason"],
        format!(
            "Rollout `{NS}/{NAME}` has an invalid spec: The Rollout \"payments-api\" is invalid: \
             spec.strategy.canary.steps[1].pause.duration: Invalid value"
        )
    );
}

#[tokio::test]
async fn a_new_generation_or_a_read_spec_starts_the_grace_again() {
    let w = World::new().await;
    w.kube.put_rollout(invalid_unread(14));
    w.wait();
    w.pass().await;
    w.advance(INVALID_SPEC_GRACE);
    // A new generation since: its time starts now.
    w.kube.put_rollout(invalid_unread(15));
    let report = w.pass().await;
    assert_eq!(report.waiting.len(), 1, "{report:?}");
    w.advance(INVALID_SPEC_GRACE - Duration::from_secs(1));
    // Argo read it and cleared the condition; then a later pass sees it
    // again: the time starts again.
    w.kube.put_rollout(canary());
    w.pass().await;
    w.kube.put_rollout(invalid_unread(15));
    w.pass().await;
    w.advance(INVALID_SPEC_GRACE - Duration::from_secs(1));
    let report = w.pass().await;
    assert_eq!(report.waiting.len(), 1, "{report:?}");
    assert!(w.answers().is_empty(), "{:?}", w.answers());
}

#[tokio::test]
async fn a_fail_reason_is_cut_to_what_the_gate_api_takes() {
    let w = World::new().await;
    let mut r = aborted();
    set(&mut r, "/status/message", json!("é".repeat(4000)));
    w.kube.put_rollout(r);
    w.wait();

    w.pass().await;
    let reason = w.answers()[0].1["reason"].as_str().unwrap().to_string();
    assert!(reason.len() <= 1024, "{} bytes", reason.len());
    assert!(reason.starts_with(&format!("Rollout `{NS}/{NAME}` was aborted: é")));
}

#[tokio::test]
async fn a_selector_of_expressions_only_finds_the_stable_replica_set_by_its_hash() {
    let w = World::new().await;
    let mut r = healthy_new();
    set(
        &mut r,
        "/spec/selector",
        json!({ "matchExpressions": [{ "key": "app", "operator": "In", "values": ["payments-api"] }] }),
    );
    w.kube.put_rollout(r);
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.released.len(), 1, "{report:?}");
    assert!(
        w.fb.proxied_paths().iter().any(|p| p
            == "/apis/apps/v1/namespaces/payments/replicasets?labelSelector=rollouts-pod-template-hash%3D7c9e1a5b4d"),
        "{:?}",
        w.fb.proxied_paths()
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

    // A long input is repeated only in part.
    let w = World::new().await;
    w.wait_with(json!({ "namespace": NS, "rollout": "X".repeat(100_000), "image": IMAGE }));
    w.pass().await;
    let reason = w.answers()[0].1["reason"].as_str().unwrap().to_string();
    assert!(reason.len() < 200, "{reason}");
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
        .await
        .expect("a snapshot for the wait");
    assert!(snap.is_final);
    assert!(!snap.provisional, "the answer was accepted");
    assert_eq!(snap.outcome.as_deref(), Some("passed"));
    assert_eq!(snap.view.revision.as_deref(), Some("14"));
    assert_eq!(snap.view.weight, 100);
    assert_eq!(snap.view.analysis_runs.len(), 1, "only its own AnalysisRun");
    assert_eq!(snap.view.analysis_runs[0].metrics.len(), 2);
}

#[tokio::test]
async fn a_wait_outside_allowed_namespaces_fails_without_a_read() {
    let w = World::with_namespaces(Namespaces::only(["checkout"])).await;
    w.kube.put_rollout(healthy_new());
    w.wait();

    let report = w.pass().await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(
        w.answers()[0].1["reason"],
        format!("`namespace` `{NS}` is not in this installation's ALLOWED_NAMESPACES")
    );
    assert!(w.fb.proxied_paths().is_empty());
}

#[tokio::test]
async fn a_refused_answer_keeps_no_final_snapshot() {
    let w = World::new().await;
    w.kube.put_rollout(healthy_new());
    w.wait();
    w.fb.lock().release_status.insert(STEP.into(), 409);

    let report = w.pass().await;
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(
        w.snapshots.get(&wait_key(RUN, STEP, ATTEMPT)).await,
        None,
        "the wait is still open: the page reads the Rollout live"
    );
}

#[tokio::test]
async fn a_refused_answer_puts_back_the_view_the_page_kept() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    w.wait();
    let (_, body) = w.data(Some(&context("open"))).await;
    assert_eq!(body["source"], "live", "{body}");
    let key = wait_key(RUN, STEP, ATTEMPT);
    let read = w.snapshots.get(&key).await.expect("the page's read");

    w.kube.put_rollout(healthy_new());
    w.fb.lock().release_status.insert(STEP.into(), 409);
    let report = w.pass().await;
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(
        w.snapshots.get(&key).await,
        Some(read),
        "neither the refused answer's view nor nothing"
    );
}

#[tokio::test]
async fn an_unreadable_rollout_is_tried_again_and_not_answered() {
    let w = World::new().await;
    w.wait(); // no Rollout in the fake: 404

    let report = w.pass().await;
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(w.answers().is_empty());
}

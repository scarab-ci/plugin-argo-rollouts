//! One plugin against the fake broker and the fake Kubernetes API, and the
//! Rollout states the tests put it in, each the fixture
//! `rollout-canary.json` with a few fields changed.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_plugin_argo_rollouts::broker::Broker;
use scarab_plugin_argo_rollouts::config::Namespaces;
use scarab_plugin_argo_rollouts::gate::{resolve_pass, GateApi, PassReport};
use scarab_plugin_argo_rollouts::snapshots::Snapshots;
use scarab_plugin_argo_rollouts::ui::{router, UiState, FRAME_CONTEXT_HEADER};

use super::fake_broker::{pending_gate, token_file, FakeBroker, ORG};
use super::fake_kube::{fixture, set, FakeKube};

pub const NS: &str = "payments";
pub const NAME: &str = "payments-api";
pub const IMAGE: &str = "ghcr.io/acme/payments-api:9f3c2e1";
pub const RUN: &str = "run-482";
pub const STEP: &str = "canary";
pub const ATTEMPT: &str = "attempt-1";
pub const DASHBOARD: &str = "https://rollouts.example.com";

pub struct World {
    pub kube: FakeKube,
    pub fb: FakeBroker,
    pub broker: Broker,
    pub api: GateApi,
    pub snapshots: Snapshots,
    pub ui: UiState,
    /// How far the gate API's clock is past its start ([`World::advance`]).
    pub elapsed: Arc<Mutex<Duration>>,
}

impl World {
    pub async fn new() -> Self {
        Self::with_namespaces(Namespaces::any()).await
    }

    /// A plugin installed with `ALLOWED_NAMESPACES` read as `namespaces`.
    pub async fn with_namespaces(namespaces: Namespaces) -> Self {
        let kube = FakeKube::new();
        kube.put_replica_sets(fixture("replicasets.json"));
        kube.put_analysis_runs(fixture("analysisruns.json"));
        let (base, fb) = FakeBroker::start(&kube).await;
        let timeout = Duration::from_secs(5);
        let broker = Broker::new(&base, token_file("broker", "broker-token-1"), timeout).unwrap();
        let elapsed = Arc::new(Mutex::new(Duration::ZERO));
        let start = Instant::now();
        let clock_elapsed = elapsed.clone();
        let api = GateApi::new(&base, token_file("api", "api-token-1"), timeout)
            .unwrap()
            .with_namespaces(namespaces.clone())
            .with_clock(Arc::new(move || start + *clock_elapsed.lock().unwrap()));
        let snapshots = Snapshots::in_memory();
        let ui = UiState::new(broker.clone(), snapshots.clone(), Some(DASHBOARD.into()))
            .with_namespaces(namespaces);
        Self {
            kube,
            fb,
            broker,
            api,
            snapshots,
            ui,
            elapsed,
        }
    }

    /// Move the gate API's clock on by `d`.
    pub fn advance(&self, d: Duration) {
        *self.elapsed.lock().unwrap() += d;
    }

    /// One open `wait-rollout` wait on the Rollout, at [`IMAGE`].
    pub fn wait(&self) {
        self.wait_with(inputs());
    }

    pub fn wait_with(&self, inputs: Value) {
        self.fb.lock().pending = vec![pending_gate(RUN, STEP, STEP, ATTEMPT, inputs)];
    }

    pub async fn pass(&self) -> PassReport {
        resolve_pass(&self.broker, &self.api, &self.snapshots, ORG)
            .await
            .unwrap()
    }

    /// `(step key, body)` of every answer.
    pub fn answers(&self) -> Vec<(String, Value)> {
        self.fb.lock().answers.clone()
    }

    /// The note bodies posted, in order.
    pub fn notes(&self) -> Vec<String> {
        self.fb
            .lock()
            .notes
            .iter()
            .map(|(_, b)| b["note"].as_str().unwrap().to_string())
            .collect()
    }

    /// `GET /ui/api/data` with `context` as the frame context header (or
    /// with `raw` as the header's value, or none).
    pub async fn data(&self, context: Option<&Value>) -> (StatusCode, Value) {
        self.data_raw(context.map(encode).as_deref()).await
    }

    pub async fn data_raw(&self, header: Option<&str>) -> (StatusCode, Value) {
        let mut req = Request::get("/ui/api/data");
        if let Some(h) = header {
            req = req.header(FRAME_CONTEXT_HEADER, h);
        }
        let resp = router(self.ui.clone())
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let content_type = resp
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24)
            .await
            .unwrap();
        assert_eq!(
            content_type.as_deref(),
            Some("application/json"),
            "every data answer is JSON, as core requires"
        );
        (status, serde_json::from_slice(&bytes).unwrap())
    }
}

pub fn inputs() -> Value {
    json!({ "namespace": NS, "rollout": NAME, "image": IMAGE })
}

/// The frame context core sends for the gate step in `state`, with the
/// inputs when the wait has been reached.
pub fn context(state: &str) -> Value {
    json!({
        "v": 1,
        "org": ORG,
        "project": "acme/payments",
        "run": RUN,
        "point": "step_panel",
        "step": STEP,
        "attempt": ATTEMPT,
        "gate": {
            "state": state,
            "resolved_at": if state == "open" { Value::Null } else { json!(1_764_842_400_000_i64) },
            "inputs": inputs(),
        }
    })
}

pub fn encode(v: &Value) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
}

// ---------------------------------------------------------------- states

/// Mid-canary at step 4 of 8 (index 3, the analysis), 20%, analysis
/// running: the fixture as it is.
pub fn canary() -> Value {
    fixture("rollout-canary.json")
}

/// Revision 14 promoted through every step: stable, Healthy.
pub fn healthy_new() -> Value {
    let mut r = canary();
    set(&mut r, "/status/phase", json!("Healthy"));
    set(&mut r, "/status/message", json!(""));
    set(&mut r, "/status/stableRS", json!("7c9e1a5b4d"));
    set(&mut r, "/status/currentStepIndex", json!(8));
    set(&mut r, "/status/updatedReplicas", json!(5));
    set(
        &mut r,
        "/status/canary/currentStepAnalysisRunStatus/status",
        json!("Successful"),
    );
    r
}

/// Revision 13, before the merge: its own template, finished and Healthy.
pub fn old_healthy() -> Value {
    let mut r = canary();
    set(&mut r, "/metadata/generation", json!(13));
    set(
        &mut r,
        "/metadata/annotations/rollout.argoproj.io~1revision",
        json!("13"),
    );
    set(
        &mut r,
        "/spec/template/spec/containers/0/image",
        json!("ghcr.io/acme/payments-api:b81d0a2"),
    );
    set(
        &mut r,
        "/spec/template/spec/initContainers/0/image",
        json!("ghcr.io/acme/payments-migrate:b81d0a2"),
    );
    set(&mut r, "/status/observedGeneration", json!("13"));
    set(&mut r, "/status/phase", json!("Healthy"));
    set(&mut r, "/status/message", json!(""));
    set(&mut r, "/status/currentPodHash", json!("5d7f9c8b6f"));
    set(&mut r, "/status/stableRS", json!("5d7f9c8b6f"));
    set(&mut r, "/status/currentStepIndex", json!(8));
    set(&mut r, "/status/canary", json!({}));
    r
}

/// Just after the merge: the spec carries revision 14's template, the
/// status still describes revision 13 (Healthy, its hash, and an abort
/// left from an earlier update).
pub fn stale() -> Value {
    let mut r = old_healthy();
    let new = canary();
    r["spec"] = new["spec"].clone();
    set(&mut r, "/metadata/generation", json!(14));
    set(&mut r, "/status/abort", json!(true));
    r
}

pub const ABORT_MESSAGE: &str = "RolloutAborted: Rollout aborted update to revision 14: Metric \"success-rate\" assessed Failed due to failed (1) > failureLimit (0)";

/// Revision 14 aborted at its analysis: traffic back on revision 13.
pub fn aborted() -> Value {
    let mut r = canary();
    set(&mut r, "/status/abort", json!(true));
    set(&mut r, "/status/abortedAt", json!("2026-12-04T10:06:12Z"));
    set(&mut r, "/status/phase", json!("Degraded"));
    set(&mut r, "/status/message", json!(ABORT_MESSAGE));
    set(
        &mut r,
        "/status/canary/currentStepAnalysisRunStatus/status",
        json!("Failed"),
    );
    r
}

pub const DEGRADED_MESSAGE: &str =
    "ProgressDeadlineExceeded: ReplicaSet \"payments-api-7c9e1a5b4d\" has timed out progressing.";

/// Revision 14 past its progress deadline.
pub fn degraded() -> Value {
    let mut r = canary();
    set(&mut r, "/status/phase", json!("Degraded"));
    set(&mut r, "/status/message", json!(DEGRADED_MESSAGE));
    r
}

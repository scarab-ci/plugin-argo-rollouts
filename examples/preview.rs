//! The step page without a cluster: `cargo run --example preview [port]`,
//! then open `http://127.0.0.1:8090/`.
//!
//! It serves what Scarab serves around the page, from fixtures:
//!
//! - `/` (and `/preview/…`): `preview/index.html`, a parent page that
//!   mounts the frame as Scarab's Run page does (a sandboxed iframe, the
//!   `scarab-frame/1` bridge, the Mono palette's theme tokens), with a
//!   switch for the Rollout's state and the theme;
//! - `/v1/plugin-frames/preview/{step.html,app.js,links.js,style.css}` and
//!   `/v1/plugin-frames/preview/fonts/…`: the page's files, with the
//!   Content-Security-Policy core sets on a frame;
//! - `/v1/plugin-frames/preview/api/data`: what the plugin's
//!   `/ui/api/data` answers, built by the plugin's own view code from the
//!   fixtures under `tests/fixtures/kube/`. The parent's token names the
//!   state (`preview-<state>`), as core's context header would name the gate.
//!
//! Nothing here reads a cluster or the network.

use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use scarab_plugin_argo_rollouts::kube::{decode, AnalysisRun, ReplicaSet, Rollout};
use scarab_plugin_argo_rollouts::ui::{font, DataAnswer, FrameGateOut};
use scarab_plugin_argo_rollouts::view::rollout_view;

const IMAGE: &str = "ghcr.io/acme/payments-api:9f3c2e1";
/// A fixed read time, so a screenshot does not change from run to run:
/// 2026-12-04 10:00 UTC.
const TAKEN_AT: i64 = 1_796_378_400_000;
/// The states the switch offers, with the gate state each is shown at.
/// `preview/parent.js` lists the same.
const STATES: [(&str, &str); 9] = [
    ("waiting", "open"),
    ("progressing", "open"),
    ("paused", "open"),
    ("blue-green", "open"),
    ("degraded", "open"),
    ("aborted", "failed"),
    ("healthy", "passed"),
    ("expired", "expired"),
    ("cancelled", "cancelled"),
];

const DEGRADED_MESSAGE: &str =
    "ProgressDeadlineExceeded: ReplicaSet \"payments-api-7c9e1a5b4d\" has timed out progressing.";

fn fixture(name: &str) -> Value {
    let raw = match name {
        "rollout" => include_str!("../tests/fixtures/kube/rollout-canary.json"),
        "replicasets" => include_str!("../tests/fixtures/kube/replicasets.json"),
        _ => include_str!("../tests/fixtures/kube/analysisruns.json"),
    };
    serde_json::from_str(raw).unwrap()
}

/// Set the field at `pointer` (a JSON pointer whose parents exist).
fn set(v: &mut Value, pointer: &str, value: Value) {
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    let target = v.pointer_mut(parent).unwrap();
    match target {
        Value::Array(items) => items[key.parse::<usize>().unwrap()] = value,
        _ => {
            target
                .as_object_mut()
                .unwrap()
                .insert(key.replace("~1", "/"), value);
        }
    }
}

fn measurements(values: &[(&str, &str)]) -> Value {
    Value::Array(
        values
            .iter()
            .map(|(phase, value)| json!({ "phase": phase, "value": value }))
            .collect(),
    )
}

/// The Rollout, its AnalysisRun and ReplicaSets in `state`. `expired` is
/// the last view read while the gate was open (mid-canary), `cancelled` the
/// paused one.
fn objects(state: &str) -> (Value, Vec<Value>, Vec<Value>) {
    let mut r = fixture("rollout");
    let mut run = fixture("analysisruns")["items"][0].clone();
    let mut sets = fixture("replicasets")["items"].as_array().unwrap().clone();
    sets.truncate(3); // the fourth is another Rollout's

    // Revision 13 is the same template in every state: the `api` image and
    // the `migrate` init container, as revision 14 has them. Only its Pod
    // counts change with the state (a canary's Pod comes out of its 5).
    set(
        &mut sets[0],
        "/spec/template/spec/initContainers",
        json!([{ "name": "migrate", "image": "ghcr.io/acme/payments-migrate:b81d0a2" }]),
    );
    let all_ok = |run: &mut Value| {
        set(run, "/status/phase", json!("Successful"));
        set(run, "/status/metricResults/0/phase", json!("Successful"));
        set(run, "/status/metricResults/1/phase", json!("Successful"));
        set(run, "/status/metricResults/0/count", json!(5));
        set(run, "/status/metricResults/1/count", json!(5));
        set(
            run,
            "/status/metricResults/0/measurements",
            measurements(&[
                ("Successful", "[0.997]"),
                ("Successful", "[0.996]"),
                ("Successful", "[0.998]"),
                ("Successful", "[0.996]"),
                ("Successful", "[0.997]"),
            ]),
        );
        set(
            run,
            "/status/metricResults/1/measurements",
            measurements(&[
                ("Successful", "[204]"),
                ("Successful", "[212]"),
                ("Successful", "[198]"),
                ("Successful", "[221]"),
                ("Successful", "[209]"),
            ]),
        );
    };
    match state {
        "degraded" => {
            set(&mut r, "/status/phase", json!("Degraded"));
            set(&mut r, "/status/message", json!(DEGRADED_MESSAGE));
            set(&mut r, "/status/readyReplicas", json!(4));
            set(&mut r, "/status/availableReplicas", json!(4));
            // The canary's Pod never became ready.
            set(&mut sets[1], "/status/readyReplicas", json!(0));
            set(&mut sets[1], "/status/availableReplicas", json!(0));
        }
        "waiting" => {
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
            set(&mut r, "/status/phase", json!("Healthy"));
            set(&mut r, "/status/message", json!(""));
            set(&mut r, "/status/currentPodHash", json!("5d7f9c8b6f"));
            set(&mut r, "/status/currentStepIndex", json!(8));
            set(&mut r, "/status/canary", json!({}));
            // Revision 13's ReplicaSet runs the template above, and all 5
            // Pods of the Healthy Rollout.
            set(&mut sets[0], "/status/replicas", json!(5));
            set(&mut sets[0], "/status/readyReplicas", json!(5));
            set(&mut sets[0], "/status/availableReplicas", json!(5));
            sets.remove(1);
            return (r, Vec::new(), sets);
        }
        "paused" | "cancelled" => {
            set(&mut r, "/status/phase", json!("Paused"));
            set(&mut r, "/status/message", json!("CanaryPauseStep"));
            set(&mut r, "/status/currentStepIndex", json!(4));
            set(
                &mut r,
                "/status/pauseConditions",
                json!([{ "reason": "CanaryPauseStep", "startTime": "2026-12-04T09:58:00Z" }]),
            );
            set(
                &mut r,
                "/status/canary/currentStepAnalysisRunStatus/status",
                json!("Successful"),
            );
            all_ok(&mut run);
        }
        "blue-green" => {
            set(
                &mut r,
                "/spec/strategy",
                json!({ "blueGreen": { "activeService": "payments-api", "previewService": "payments-api-preview", "autoPromotionEnabled": false } }),
            );
            set(&mut r, "/status/phase", json!("Paused"));
            set(&mut r, "/status/message", json!("BlueGreenPause"));
            set(&mut r, "/status/canary", json!({}));
            set(
                &mut r,
                "/status/blueGreen",
                json!({ "activeSelector": "5d7f9c8b6f", "previewSelector": "7c9e1a5b4d" }),
            );
            set(
                &mut r,
                "/status/pauseConditions",
                json!([{ "reason": "BlueGreenPause", "startTime": "2026-12-04T09:58:00Z" }]),
            );
            // The active revision runs all 5 Pods, the preview its own 5.
            set(&mut sets[0], "/status/replicas", json!(5));
            set(&mut sets[0], "/status/readyReplicas", json!(5));
            set(&mut sets[0], "/status/availableReplicas", json!(5));
            set(&mut sets[1], "/status/replicas", json!(5));
            set(&mut sets[1], "/status/readyReplicas", json!(5));
            return (r, Vec::new(), sets);
        }
        "aborted" => {
            set(&mut r, "/status/abort", json!(true));
            set(&mut r, "/status/phase", json!("Degraded"));
            set(&mut r, "/status/message", json!("RolloutAborted: Rollout aborted update to revision 14: Metric \"success-rate\" assessed Failed due to failed (2) > failureLimit (1)"));
            set(
                &mut r,
                "/status/canary/currentStepAnalysisRunStatus/status",
                json!("Failed"),
            );
            set(&mut run, "/status/phase", json!("Failed"));
            set(
                &mut run,
                "/status/message",
                json!(
                    "Metric \"success-rate\" assessed Failed due to failed (2) > failureLimit (1)"
                ),
            );
            set(&mut run, "/status/metricResults/0/phase", json!("Failed"));
            set(
                &mut run,
                "/status/metricResults/0/message",
                json!("failed (2) > failureLimit (1)"),
            );
            set(
                &mut run,
                "/status/metricResults/0/measurements",
                measurements(&[
                    ("Successful", "[0.995]"),
                    ("Failed", "[0.981]"),
                    ("Failed", "[0.972]"),
                ]),
            );
            set(
                &mut run,
                "/status/metricResults/1/phase",
                json!("Successful"),
            );
            // The abort scales the canary down and revision 13 back to 5.
            set(&mut sets[0], "/status/replicas", json!(5));
            set(&mut sets[0], "/status/readyReplicas", json!(5));
            set(&mut sets[0], "/status/availableReplicas", json!(5));
            set(&mut sets[1], "/status/replicas", json!(0));
            set(&mut sets[1], "/status/readyReplicas", json!(0));
        }
        "healthy" => {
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
            all_ok(&mut run);
            set(&mut sets[0], "/status/replicas", json!(0));
            set(&mut sets[0], "/status/readyReplicas", json!(0));
            set(&mut sets[1], "/status/replicas", json!(5));
            set(&mut sets[1], "/status/readyReplicas", json!(5));
        }
        _ => {} // progressing and expired: the fixture as it is
    }
    (r, vec![run], sets)
}

/// What the plugin's `/ui/api/data` answers in `state`.
fn answer(state: &str) -> Option<DataAnswer> {
    let (_, gate) = STATES.iter().find(|(s, _)| *s == state)?;
    let (r, runs, sets) = objects(state);
    let rollout: Rollout = decode(r).unwrap();
    let runs: Vec<AnalysisRun> = runs.into_iter().map(|v| decode(v).unwrap()).collect();
    let sets: Vec<ReplicaSet> = sets.into_iter().map(|v| decode(v).unwrap()).collect();
    let open = *gate == "open";
    // The plugin keeps a final snapshot only of a gate it answered.
    let answered = matches!(*gate, "passed" | "failed");
    Some(DataAnswer {
        source: if open { "live" } else { "snapshot" }.into(),
        gate: FrameGateOut {
            state: gate.to_string(),
            resolved_at: (!open).then_some(TAKEN_AT),
        },
        taken_at: Some(TAKEN_AT),
        is_final: answered,
        rollout: Some(rollout_view(&rollout, IMAGE, &runs, &sets)),
        error: None,
    })
}

const BASE_PATH: &str = "/v1/plugin-frames/preview/";

/// The headers core sets on every frame response. `origin` is the web
/// UI's, the one page that may embed the frame.
fn frame_headers(origin: &str, base: &str, content_type: &'static str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    let csp = format!(
        "sandbox allow-scripts; default-src 'none'; script-src {base}; style-src {base} 'unsafe-inline'; \
         img-src {base} data:; font-src {base}; connect-src {base}; frame-ancestors {origin}; \
         base-uri 'none'; form-action 'none'"
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&csp).unwrap(),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .map(|p| p.parse().expect("a port number"))
        .unwrap_or(8090);
    let origin = format!("http://127.0.0.1:{port}");
    let base = format!("{origin}{BASE_PATH}");

    let page = |body: &'static str, ty: &'static str| {
        move || async move { ([(header::CONTENT_TYPE, ty)], body).into_response() }
    };
    let file_base = base.clone();
    let data_base = base.clone();
    let file_origin = origin.clone();
    let font_base = base.clone();
    let font_origin = origin.clone();
    let data_origin = origin.clone();
    let app = Router::new()
        .route(
            "/",
            get(page(
                include_str!("../preview/index.html"),
                "text/html; charset=utf-8",
            )),
        )
        .route(
            "/preview/index.html",
            get(page(
                include_str!("../preview/index.html"),
                "text/html; charset=utf-8",
            )),
        )
        .route(
            "/preview/parent.js",
            get(page(
                include_str!("../preview/parent.js"),
                "text/javascript; charset=utf-8",
            )),
        )
        .route(
            "/v1/plugin-frames/preview/{file}",
            get(move |Path(file): Path<String>| {
                let base = file_base.clone();
                let origin = file_origin.clone();
                async move {
                    let (ty, body) = match file.as_str() {
                        "step.html" => {
                            ("text/html; charset=utf-8", include_str!("../ui/step.html"))
                        }
                        "app.js" => (
                            "text/javascript; charset=utf-8",
                            include_str!("../ui/app.js"),
                        ),
                        "links.js" => (
                            "text/javascript; charset=utf-8",
                            include_str!("../ui/links.js"),
                        ),
                        "style.css" => ("text/css; charset=utf-8", include_str!("../ui/style.css")),
                        _ => return StatusCode::NOT_FOUND.into_response(),
                    };
                    (frame_headers(&origin, &base, ty), body).into_response()
                }
            }),
        )
        .route(
            "/v1/plugin-frames/preview/fonts/{name}",
            get(move |Path(name): Path<String>| {
                let base = font_base.clone();
                let origin = font_origin.clone();
                async move {
                    match font(&name) {
                        Some(body) => {
                            (frame_headers(&origin, &base, "font/woff2"), body).into_response()
                        }
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        )
        .route(
            "/v1/plugin-frames/preview/api/data",
            get(move |headers: HeaderMap| {
                let base = data_base.clone();
                let origin = data_origin.clone();
                async move {
                    let mut h = frame_headers(&origin, &base, "application/json");
                    h.remove(header::CONTENT_TYPE);
                    let state = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer preview-"))
                        .map(str::to_string);
                    match state.as_deref().and_then(answer) {
                        Some(a) => (h, Json(a)).into_response(),
                        None => (
                            StatusCode::UNAUTHORIZED,
                            h,
                            Json(json!({ "error": "no frame token" })),
                        )
                            .into_response(),
                    }
                }
            })
            .options(|| async {
                (
                    StatusCode::NO_CONTENT,
                    [
                        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                        (header::ACCESS_CONTROL_ALLOW_HEADERS, "authorization"),
                        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET"),
                        (header::ACCESS_CONTROL_MAX_AGE, "600"),
                    ],
                )
            }),
        );

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind the preview port");
    println!(
        "preview: {origin}/  (states: {})",
        STATES.map(|(s, _)| s).join(", ")
    );
    axum::serve(listener, app).await.unwrap();
}

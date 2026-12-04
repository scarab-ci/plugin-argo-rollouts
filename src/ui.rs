//! The page Scarab shows below a `wait-rollout` step (manifest `ui`,
//! point `step_panel`), served on the endpoint port. Core forwards two
//! kinds of request here:
//!
//! - **static files**, `/ui/step.html`, `/ui/app.js`, `/ui/style.css`:
//!   the same for every viewer and Run, with no context. Anyone who knows
//!   the installation id can read them, so they hold no secret and no data;
//! - **data**, `/ui/api/data`: core checks the viewer's frame token and
//!   strips it, then adds the `x-scarab-frame-context` header: base64url
//!   JSON naming the Run, the step, the attempt and the gate's state and
//!   inputs. This process never sees a viewer's credential; it reads only
//!   that header.
//!
//! `/ui/api/data` answers the Rollout the gate's inputs name
//! ([`DataAnswer`]): read now while the gate is open (shared by every
//! viewer for [`LIVE_CACHE_TTL`]), and the snapshot kept for the wait once
//! the gate has ended, never the Rollout as it is now
//! ([`crate::snapshots`]). A missing or unreadable header is 400; a context
//! without the gate's inputs (the gate has not reached its wait) is 404.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::broker::{encode_component, Broker};
use crate::config::Namespaces;
use crate::gate::{read_inputs, Inputs};
use crate::kube::{read_analysis_runs, read_replica_sets, read_rollout};
use crate::snapshots::{now_ms, wait_key, Snapshot, Snapshots};
use crate::view::{rollout_view, RolloutView};

/// The header core passes the context in (core's
/// `PLUGIN_FRAME_CONTEXT_HEADER`).
pub const FRAME_CONTEXT_HEADER: &str = "x-scarab-frame-context";
/// The largest context header read (core sends at most 8 KiB of JSON).
pub const MAX_CONTEXT_HEADER_BYTES: usize = 12 * 1024;
/// How long one live read of a Rollout answers every viewer: the page polls
/// every 5 s, and N viewers must not make N reads.
pub const LIVE_CACHE_TTL: Duration = Duration::from_secs(3);
/// The point this page is contributed at.
pub const STEP_PANEL: &str = "step_panel";

const STEP_HTML: &str = include_str!("../ui/step.html");
const APP_JS: &str = include_str!("../ui/app.js");
const STYLE_CSS: &str = include_str!("../ui/style.css");

/// The context core sends with a data request. Fields this plugin does not
/// read are ignored, so core may add some under the same `v`.
#[derive(Debug, Clone, Deserialize)]
pub struct FrameContext {
    pub v: u32,
    pub org: String,
    #[serde(default)]
    pub project: Option<String>,
    pub run: String,
    pub point: String,
    #[serde(default)]
    pub step: Option<String>,
    #[serde(default)]
    pub attempt: Option<String>,
    #[serde(default)]
    pub gate: Option<FrameGate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameGate {
    /// `open` | `passed` | `failed` | `expired` | `not_reached`.
    pub state: String,
    /// When it ended (Unix ms), or null.
    #[serde(default)]
    pub resolved_at: Option<i64>,
    /// The gate's inputs, only once the wait is reached.
    #[serde(default, skip_serializing)]
    pub inputs: Option<Value>,
}

/// Read the context header: base64url (padding optional) of a JSON object
/// with `v: 1` and a Run.
pub fn decode_context(raw: &str) -> Result<FrameContext, String> {
    if raw.len() > MAX_CONTEXT_HEADER_BYTES {
        return Err("the frame context is too large".into());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.trim().trim_end_matches('='))
        .map_err(|e| format!("the frame context is not base64url: {e}"))?;
    let ctx: FrameContext = serde_json::from_slice(&bytes)
        .map_err(|e| format!("the frame context is not the expected JSON: {e}"))?;
    if ctx.v != 1 {
        return Err(format!("frame context version {} is not 1", ctx.v));
    }
    if ctx.run.is_empty() {
        return Err("the frame context names no Run".into());
    }
    Ok(ctx)
}

/// What `/ui/api/data` answers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataAnswer {
    /// `live` (read while the gate is open), `snapshot` (kept for the wait
    /// once it ended), or `none` (it ended and nothing was kept).
    pub source: String,
    pub gate: FrameGateOut,
    /// When `rollout` was read (Unix ms).
    pub taken_at: Option<i64>,
    /// The snapshot was taken by the plugin as it answered the gate.
    #[serde(rename = "final")]
    pub is_final: bool,
    pub rollout: Option<RolloutView>,
    /// The Argo Rollouts dashboard page of this Rollout, when configured.
    pub dashboard_url: Option<String>,
    /// Why `rollout` is not current (a read failed), or why there is none.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameGateOut {
    pub state: String,
    pub resolved_at: Option<i64>,
}

/// One live read, shared by viewers for [`LIVE_CACHE_TTL`].
type LiveEntry = (Instant, Result<RolloutView, String>);
/// Live reads by namespace, Rollout and image.
type LiveCache = Arc<Mutex<HashMap<(String, String, String), LiveEntry>>>;

/// What the page's handlers share. Cheap to clone.
#[derive(Clone)]
pub struct UiState {
    broker: Broker,
    snapshots: Snapshots,
    dashboard_url: Option<String>,
    namespaces: Namespaces,
    live: LiveCache,
}

impl UiState {
    pub fn new(broker: Broker, snapshots: Snapshots, dashboard_url: Option<String>) -> Self {
        Self {
            broker,
            snapshots,
            dashboard_url,
            namespaces: Namespaces::any(),
            live: Arc::default(),
        }
    }

    /// Show only Rollouts in `namespaces`; a context naming another is
    /// answered 404 with the reason, before any read.
    pub fn with_namespaces(mut self, namespaces: Namespaces) -> Self {
        self.namespaces = namespaces;
        self
    }

    /// The Rollout read now, or by another viewer under
    /// [`LIVE_CACHE_TTL`] ago.
    async fn live_view(&self, inputs: &Inputs) -> Result<RolloutView, String> {
        let key = (
            inputs.namespace.clone(),
            inputs.rollout.clone(),
            inputs.image.clone(),
        );
        {
            let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
            live.retain(|_, (at, _)| at.elapsed() < LIVE_CACHE_TTL);
            if let Some((_, view)) = live.get(&key) {
                return view.clone();
            }
        }
        let view = self.read_view(inputs).await;
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, (Instant::now(), view.clone()));
        view
    }

    async fn read_view(&self, inputs: &Inputs) -> Result<RolloutView, String> {
        let name = format!("{}/{}", inputs.namespace, inputs.rollout);
        let rollout = read_rollout(&self.broker, &inputs.namespace, &inputs.rollout)
            .await
            .map_err(|e| match e.status() {
                Some(404) => format!("Rollout `{name}` was not found"),
                _ => format!("cannot read Rollout `{name}`: {e}"),
            })?;
        let (runs, sets) = futures::join!(
            read_analysis_runs(&self.broker, &rollout),
            read_replica_sets(&self.broker, &rollout)
        );
        let runs = runs.map_err(|e| format!("cannot read the AnalysisRuns of `{name}`: {e}"))?;
        let sets = sets.map_err(|e| format!("cannot read the ReplicaSets of `{name}`: {e}"))?;
        Ok(rollout_view(&rollout, &inputs.image, &runs, &sets))
    }

    fn dashboard_link(&self, inputs: &Inputs) -> Option<String> {
        self.dashboard_url.as_ref().map(|base| {
            format!(
                "{base}/rollouts/rollout/{}/{}",
                encode_component(&inputs.namespace),
                encode_component(&inputs.rollout)
            )
        })
    }
}

/// The page's routes, under `/ui/`.
pub fn router(state: UiState) -> Router {
    Router::new()
        .route("/ui/step.html", get(step_html))
        .route("/ui/app.js", get(app_js))
        .route("/ui/style.css", get(style_css))
        .route("/ui/api/data", get(data))
        .fallback(|| async { problem(StatusCode::NOT_FOUND, "not found") })
        .with_state(state)
}

fn file(content_type: &'static str, body: &'static str) -> Response {
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        body,
    )
        .into_response()
}

async fn step_html() -> Response {
    file("text/html; charset=utf-8", STEP_HTML)
}

async fn app_js() -> Response {
    file("text/javascript; charset=utf-8", APP_JS)
}

async fn style_css() -> Response {
    file("text/css; charset=utf-8", STYLE_CSS)
}

/// A JSON error: core passes back only the content types it allows, and
/// JSON is one.
fn problem(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

async fn data(State(state): State<UiState>, headers: HeaderMap) -> Response {
    let Some(raw) = headers.get(FRAME_CONTEXT_HEADER) else {
        return problem(StatusCode::BAD_REQUEST, "no frame context");
    };
    let ctx = match raw
        .to_str()
        .map_err(|_| "the frame context is not ASCII".to_string())
        .and_then(decode_context)
    {
        Ok(c) => c,
        Err(e) => return problem(StatusCode::BAD_REQUEST, &e),
    };
    if ctx.point != STEP_PANEL {
        return problem(StatusCode::NOT_FOUND, "this page shows only at a gate step");
    }
    let (Some(gate), Some(step)) = (ctx.gate.as_ref(), ctx.step.as_deref()) else {
        return problem(StatusCode::NOT_FOUND, "the context names no gate step");
    };
    let Some(raw_inputs) = gate.inputs.as_ref() else {
        return problem(StatusCode::NOT_FOUND, "the gate has not reached its wait");
    };
    let inputs = match read_inputs(raw_inputs, &state.namespaces) {
        Some(Ok(i)) => i,
        Some(Err(e)) => return problem(StatusCode::NOT_FOUND, &e),
        None => return problem(StatusCode::NOT_FOUND, "the gate's inputs name no Rollout"),
    };
    let key = wait_key(&ctx.run, step, ctx.attempt.as_deref().unwrap_or(""));
    let gate_out = FrameGateOut {
        state: gate.state.clone(),
        resolved_at: gate.resolved_at,
    };
    let dashboard_url = state.dashboard_link(&inputs);
    let answer = if gate.state == "open" {
        match state.live_view(&inputs).await {
            Ok(view) => {
                let taken_at = now_ms();
                state.snapshots.put(
                    std::slice::from_ref(&key),
                    &Snapshot {
                        taken_at,
                        is_final: false,
                        outcome: None,
                        view: view.clone(),
                    },
                );
                DataAnswer {
                    source: "live".into(),
                    gate: gate_out,
                    taken_at: Some(taken_at),
                    is_final: false,
                    rollout: Some(view),
                    dashboard_url,
                    error: None,
                }
            }
            // The last view the page showed, with why it is not current.
            Err(e) => {
                let last = state.snapshots.get(&key);
                DataAnswer {
                    source: "live".into(),
                    gate: gate_out,
                    taken_at: last.as_ref().map(|s| s.taken_at),
                    is_final: false,
                    rollout: last.map(|s| s.view),
                    dashboard_url,
                    error: Some(e),
                }
            }
        }
    } else {
        match state.snapshots.get(&key) {
            Some(s) => DataAnswer {
                source: "snapshot".into(),
                gate: gate_out,
                taken_at: Some(s.taken_at),
                is_final: s.is_final,
                rollout: Some(s.view),
                dashboard_url,
                error: None,
            },
            None => DataAnswer {
                source: "none".into(),
                gate: gate_out,
                taken_at: None,
                is_final: false,
                rollout: None,
                dashboard_url,
                error: Some(
                    "The plugin kept no view of this Rollout from while the gate was open.".into(),
                ),
            },
        }
    };
    Json(answer).into_response()
}

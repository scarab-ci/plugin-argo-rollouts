//! The page Scarab shows below a `wait-rollout` step (manifest `ui`,
//! point `step_panel`), served on the endpoint port. Core forwards two
//! kinds of request here:
//!
//! - **static files**, `/ui/step.html`, `/ui/app.js`, `/ui/style.css` and
//!   the fonts under `/ui/fonts/` ([`FONTS`]): the same for every viewer
//!   and Run, with no context, each with an
//!   `ETag` (a matching `If-None-Match` is 304). Anyone who knows the
//!   installation id can read them, so they hold no secret and no data;
//! - **data**, `/ui/api/data`: core checks the viewer's frame token and
//!   strips it, then adds the `x-scarab-frame-context` header: base64url
//!   JSON naming the Run, the step, the attempt and the gate's state and
//!   inputs. This process never sees a viewer's credential; it reads only
//!   that header.
//!
//! `/ui/api/data` answers the Rollout the gate's inputs name
//! ([`DataAnswer`]): read now while the gate is open (one read at a time
//! per Rollout, shared by every viewer while it runs and for
//! [`LIVE_CACHE_TTL`] after), and the snapshot kept for the wait once the
//! gate has ended (any state but `open`), never the Rollout as it is now
//! ([`crate::snapshots`]). A missing or unreadable header is 400; a context
//! without the gate's inputs (the gate has not reached its wait, or core
//! left them out for size) or naming a namespace outside
//! `ALLOWED_NAMESPACES` is 404. A failed read is logged whole; the viewer
//! gets its HTTP status only, never the upstream body.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::broker::{encode_component, Broker, BrokerError};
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

/// The fonts of Scarab's text styles, served under `/ui/fonts/`: a frame
/// may load fonts only from its own path, so the page cannot use the web
/// UI's. The same files the web UI uses (`@fontsource` 5.2.8, latin);
/// their licence, the SIL Open Font License 1.1, is beside them in
/// `ui/fonts/`.
pub const FONTS: [(&str, &[u8]); 3] = [
    (
        "inter-latin-400-normal.woff2",
        include_bytes!("../ui/fonts/inter-latin-400-normal.woff2"),
    ),
    (
        "inter-latin-600-normal.woff2",
        include_bytes!("../ui/fonts/inter-latin-600-normal.woff2"),
    ),
    (
        "jetbrains-mono-latin-500-normal.woff2",
        include_bytes!("../ui/fonts/jetbrains-mono-latin-500-normal.woff2"),
    ),
];

/// The bytes of font `name` of [`FONTS`].
pub fn font(name: &str) -> Option<&'static [u8]> {
    FONTS.iter().find(|(n, _)| *n == name).map(|(_, b)| *b)
}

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
    /// `open` | `passed` | `failed` | `expired` | `cancelled` |
    /// `not_reached`. Any state but `open` is read as ended.
    pub state: String,
    /// When it ended (Unix ms), or null.
    #[serde(default)]
    pub resolved_at: Option<i64>,
    /// The gate's inputs, only once the wait is reached.
    #[serde(default, skip_serializing)]
    pub inputs: Option<Value>,
    /// Core left `inputs` out: the context would have been over its size
    /// limit.
    #[serde(default, skip_serializing)]
    pub inputs_omitted: bool,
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

/// One live read: every viewer that asks while it runs waits for it, and
/// its result (stamped when the read ended) answers for
/// [`LIVE_CACHE_TTL`] after.
type LiveRead = Arc<tokio::sync::OnceCell<(Instant, Result<RolloutView, String>)>>;
/// A live read's key: namespace, Rollout and image.
type LiveKey = (String, String, String);
/// Live reads by [`LiveKey`].
type LiveCache = Arc<Mutex<HashMap<LiveKey, LiveRead>>>;

/// One viewer's hold on a live read. Dropped with the read not done (the
/// viewer went away and its read was cancelled) and with no other viewer
/// waiting on it, it removes the read from the cache, so a cancelled read
/// never stays there.
struct LiveHold<'a> {
    live: &'a LiveCache,
    key: LiveKey,
    read: LiveRead,
}

impl Drop for LiveHold<'_> {
    fn drop(&mut self) {
        if self.read.initialized() {
            return;
        }
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        // Holds are taken under this lock, so the count cannot grow while it
        // is held: 2 is the cache's and this one's.
        let only_this = live
            .get(&self.key)
            .is_some_and(|r| Arc::ptr_eq(r, &self.read))
            && Arc::strong_count(&self.read) == 2;
        if only_this {
            live.remove(&self.key);
        }
    }
}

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

    /// The Rollout read now: by this call, by a read another viewer's call
    /// started and this one waits for, or by one that ended under
    /// [`LIVE_CACHE_TTL`] ago.
    async fn live_view(&self, inputs: &Inputs) -> Result<RolloutView, String> {
        let key = (
            inputs.namespace.clone(),
            inputs.rollout.clone(),
            inputs.image.clone(),
        );
        let hold = {
            let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
            // A read still running is kept; an ended one for its TTL.
            live.retain(|_, read| {
                read.get()
                    .is_none_or(|(ended, _)| ended.elapsed() < LIVE_CACHE_TTL)
            });
            let read = live.entry(key.clone()).or_default().clone();
            LiveHold {
                live: &self.live,
                key,
                read,
            }
        };
        let (_, view) = hold
            .read
            .get_or_init(|| async {
                let view = self.read_view(inputs).await;
                (Instant::now(), view)
            })
            .await;
        view.clone()
    }

    async fn read_view(&self, inputs: &Inputs) -> Result<RolloutView, String> {
        let name = format!("{}/{}", inputs.namespace, inputs.rollout);
        let rollout = read_rollout(&self.broker, &inputs.namespace, &inputs.rollout)
            .await
            .map_err(|e| match e.status() {
                Some(404) => format!("Rollout `{name}` was not found"),
                _ => viewer_error(&format!("cannot read Rollout `{name}`"), &e),
            })?;
        let (runs, sets) = futures::join!(
            read_analysis_runs(&self.broker, &rollout),
            read_replica_sets(&self.broker, &rollout)
        );
        let runs = runs
            .map_err(|e| viewer_error(&format!("cannot read the AnalysisRuns of `{name}`"), &e))?;
        let sets = sets
            .map_err(|e| viewer_error(&format!("cannot read the ReplicaSets of `{name}`"), &e))?;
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

/// What a viewer is told of a failed read (`what` failed, and the HTTP
/// status when there is one). The error itself, with the upstream body the
/// broker passed back, goes only to the log.
fn viewer_error(what: &str, e: &BrokerError) -> String {
    tracing::warn!(error = %e, status = ?e.status(), "rollouts: page read failed: {what}");
    match e {
        BrokerError::Status { status, .. } => format!("{what}: the broker answered {status}"),
        BrokerError::Transport(_) => format!("{what}: the broker did not answer"),
        BrokerError::Token(_) => format!("{what}: the plugin cannot read its broker token"),
        BrokerError::Decode(_) => format!("{what}: the answer could not be read"),
    }
}

/// The page's routes, under `/ui/`.
pub fn router(state: UiState) -> Router {
    Router::new()
        .route("/ui/step.html", get(step_html))
        .route("/ui/app.js", get(app_js))
        .route("/ui/style.css", get(style_css))
        .route("/ui/fonts/{name}", get(font_file))
        .route("/ui/api/data", get(data))
        .fallback(|| async { problem(StatusCode::NOT_FOUND, "not found") })
        .with_state(state)
}

/// A strong ETag of `body`: FNV-1a, 64 bits. It only tells one build's
/// file from another's.
fn etag(body: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in body {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("\"{h:016x}\"")
}

/// A static file with its ETag: 304 when `If-None-Match` names it.
fn file(headers: &HeaderMap, content_type: &'static str, body: &'static [u8]) -> Response {
    let tag = etag(body);
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == tag));
    let mut resp = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        body.into_response()
    };
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(v) = HeaderValue::from_str(&tag) {
        h.insert(header::ETAG, v);
    }
    resp
}

async fn step_html(headers: HeaderMap) -> Response {
    file(&headers, "text/html; charset=utf-8", STEP_HTML.as_bytes())
}

async fn app_js(headers: HeaderMap) -> Response {
    file(
        &headers,
        "text/javascript; charset=utf-8",
        APP_JS.as_bytes(),
    )
}

async fn style_css(headers: HeaderMap) -> Response {
    file(&headers, "text/css; charset=utf-8", STYLE_CSS.as_bytes())
}

async fn font_file(Path(name): Path<String>, headers: HeaderMap) -> Response {
    match font(&name) {
        Some(body) => file(&headers, "font/woff2", body),
        None => problem(StatusCode::NOT_FOUND, "not found"),
    }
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
        let why = if gate.inputs_omitted {
            "Scarab left the gate's inputs out of the frame context: they are over its size limit"
        } else {
            "the gate has not reached its wait"
        };
        return problem(StatusCode::NOT_FOUND, why);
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
                state
                    .snapshots
                    .put(
                        std::slice::from_ref(&key),
                        &Snapshot {
                            taken_at,
                            is_final: false,
                            provisional: false,
                            outcome: None,
                            view: view.clone(),
                        },
                    )
                    .await;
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
                let last = state.snapshots.get(&key).await;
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
        match state.snapshots.get(&key).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hold<'a>(live: &'a LiveCache, key: &LiveKey) -> LiveHold<'a> {
        let read = live.lock().unwrap().entry(key.clone()).or_default().clone();
        LiveHold {
            live,
            key: key.clone(),
            read,
        }
    }

    #[test]
    fn a_read_cancelled_by_its_last_viewer_leaves_the_cache() {
        let live: LiveCache = Arc::default();
        let key: LiveKey = ("payments".into(), "web".into(), "web:1".into());
        let first = hold(&live, &key);
        let second = hold(&live, &key);
        drop(first);
        assert!(
            live.lock().unwrap().contains_key(&key),
            "another viewer waits on it"
        );
        drop(second);
        assert!(!live.lock().unwrap().contains_key(&key));

        let done = hold(&live, &key);
        assert!(done
            .read
            .set((Instant::now(), Err("unreadable".into())))
            .is_ok());
        drop(done);
        assert!(
            live.lock().unwrap().contains_key(&key),
            "a done read stays for its TTL"
        );
    }
}

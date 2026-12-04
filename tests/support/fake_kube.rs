//! A fake Kubernetes API server: the five reads the plugin's read rules
//! allow, over objects a test puts in it (the fixtures under
//! `tests/fixtures/kube/`, changed with [`set`]):
//!
//! - `GET /version`;
//! - `GET /apis/argoproj.io/v1alpha1/namespaces/{ns}/rollouts/{name}`;
//! - `GET /apis/argoproj.io/v1alpha1/namespaces/{ns}/analysisruns`, with an
//!   optional `labelSelector` of `key=value` terms;
//! - `GET /apis/argoproj.io/v1alpha1/namespaces/{ns}/analysisruns/{name}`;
//! - `GET /apis/apps/v1/namespaces/{ns}/replicasets`, with `labelSelector`.
//!
//! Every route wants the cluster token, which only the broker holds; a
//! missing object is the API server's 404 `Status`. It records each path
//! and query it is asked for.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

/// The token the admin bound to the `kubernetes` connection.
pub const KUBE_TOKEN: &str = "kube-sa-token-s3cr3t";

pub fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/kube/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// Set `pointer` (a JSON pointer) in `v` to `value`, making objects on the
/// way.
pub fn set(v: &mut Value, pointer: &str, value: Value) {
    let mut cur = v;
    let parts: Vec<String> = pointer
        .split('/')
        .skip(1)
        .map(|p| p.replace("~1", "/").replace("~0", "~"))
        .collect();
    for (i, part) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            match cur {
                Value::Array(a) => a[part.parse::<usize>().unwrap()] = value,
                _ => {
                    cur.as_object_mut().unwrap().insert(part.clone(), value);
                }
            }
            return;
        }
        cur = match cur {
            Value::Array(a) => &mut a[part.parse::<usize>().unwrap()],
            _ => cur
                .as_object_mut()
                .unwrap()
                .entry(part.clone())
                .or_insert_with(|| json!({})),
        };
    }
}

#[derive(Default)]
pub struct Inner {
    pub rollouts: BTreeMap<(String, String), Value>,
    pub analysis_runs: Vec<Value>,
    pub replica_sets: Vec<Value>,
    /// Every request, as path and query.
    pub requests: Vec<String>,
    /// Requests without the cluster token.
    pub unauthorized: usize,
}

/// The fake. Cheap to clone; clones share state.
#[derive(Clone, Default)]
pub struct FakeKube {
    pub inner: Arc<Mutex<Inner>>,
}

impl FakeKube {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn put_rollout(&self, rollout: Value) {
        let ns = rollout["metadata"]["namespace"]
            .as_str()
            .unwrap()
            .to_string();
        let name = rollout["metadata"]["name"].as_str().unwrap().to_string();
        self.lock().rollouts.insert((ns, name), rollout);
    }

    pub fn put_analysis_runs(&self, list: Value) {
        self.lock().analysis_runs = list["items"].as_array().unwrap().clone();
    }

    pub fn put_replica_sets(&self, list: Value) {
        self.lock().replica_sets = list["items"].as_array().unwrap().clone();
    }

    /// How many requests asked for a path starting with `prefix`.
    pub fn count(&self, prefix: &str) -> usize {
        self.lock()
            .requests
            .iter()
            .filter(|r| r.starts_with(prefix))
            .count()
    }
}

pub fn router(kube: FakeKube) -> Router {
    Router::new()
        .route("/version", get(version))
        .route(
            "/apis/argoproj.io/v1alpha1/namespaces/{ns}/rollouts/{name}",
            get(rollout),
        )
        .route(
            "/apis/argoproj.io/v1alpha1/namespaces/{ns}/analysisruns",
            get(analysis_runs),
        )
        .route(
            "/apis/argoproj.io/v1alpha1/namespaces/{ns}/analysisruns/{name}",
            get(analysis_run),
        )
        .route(
            "/apis/apps/v1/namespaces/{ns}/replicasets",
            get(replica_sets),
        )
        .fallback(|| async { not_found("the server could not find the requested resource") })
        .with_state(kube)
}

fn not_found(message: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "message": message, "reason": "NotFound", "code": 404
        })),
    )
        .into_response()
}

/// Record the request; `false` when it lacks the cluster token.
fn admit(k: &FakeKube, uri: &Uri, headers: &HeaderMap) -> bool {
    let mut inner = k.lock();
    inner.requests.push(match uri.query() {
        Some(q) => format!("{}?{q}", uri.path()),
        None => uri.path().to_string(),
    });
    let ok = headers.get("authorization").and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {KUBE_TOKEN}"));
    if !ok {
        inner.unauthorized += 1;
    }
    ok
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "kind": "Status", "code": 401 })),
    )
        .into_response()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `labelSelector` terms of a query, `key=value` each.
fn selector(uri: &Uri) -> Vec<(String, String)> {
    let Some(q) = uri.query() else {
        return Vec::new();
    };
    q.split('&')
        .filter_map(|p| p.split_once('='))
        .filter(|(k, _)| *k == "labelSelector")
        .flat_map(|(_, v)| {
            percent_decode(v)
                .split(',')
                .filter_map(|t| t.split_once('='))
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn selected(item: &Value, ns: &str, terms: &[(String, String)]) -> bool {
    item["metadata"]["namespace"] == ns
        && terms
            .iter()
            .all(|(k, v)| item["metadata"]["labels"][k].as_str() == Some(v.as_str()))
}

async fn version(State(k): State<FakeKube>, uri: Uri, headers: HeaderMap) -> Response {
    if !admit(&k, &uri, &headers) {
        return unauthorized();
    }
    Json(json!({ "major": "1", "minor": "31", "gitVersion": "v1.31.2", "platform": "linux/arm64" }))
        .into_response()
}

async fn rollout(
    State(k): State<FakeKube>,
    Path((ns, name)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if !admit(&k, &uri, &headers) {
        return unauthorized();
    }
    match k.lock().rollouts.get(&(ns, name.clone())) {
        Some(r) => Json(r.clone()).into_response(),
        None => not_found(&format!("rollouts.argoproj.io \"{name}\" not found")),
    }
}

async fn analysis_runs(
    State(k): State<FakeKube>,
    Path(ns): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if !admit(&k, &uri, &headers) {
        return unauthorized();
    }
    let terms = selector(&uri);
    let items: Vec<Value> = k
        .lock()
        .analysis_runs
        .iter()
        .filter(|i| selected(i, &ns, &terms))
        .cloned()
        .collect();
    Json(json!({ "apiVersion": "argoproj.io/v1alpha1", "kind": "AnalysisRunList", "items": items }))
        .into_response()
}

async fn analysis_run(
    State(k): State<FakeKube>,
    Path((ns, name)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if !admit(&k, &uri, &headers) {
        return unauthorized();
    }
    let found = k
        .lock()
        .analysis_runs
        .iter()
        .find(|i| {
            i["metadata"]["namespace"] == ns.as_str() && i["metadata"]["name"] == name.as_str()
        })
        .cloned();
    match found {
        Some(r) => Json(r).into_response(),
        None => not_found(&format!("analysisruns.argoproj.io \"{name}\" not found")),
    }
}

async fn replica_sets(
    State(k): State<FakeKube>,
    Path(ns): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if !admit(&k, &uri, &headers) {
        return unauthorized();
    }
    let terms = selector(&uri);
    let items: Vec<Value> = k
        .lock()
        .replica_sets
        .iter()
        .filter(|i| selected(i, &ns, &terms))
        .cloned()
        .collect();
    Json(json!({ "apiVersion": "apps/v1", "kind": "ReplicaSetList", "items": items }))
        .into_response()
}

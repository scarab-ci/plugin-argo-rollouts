//! The step page's server (`ui::router`), called in process as core's frame
//! route calls it: the static files with no context, and `/ui/api/data`
//! with the `x-scarab-frame-context` header core adds.

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_plugin_argo_rollouts::config::Namespaces;
use scarab_plugin_argo_rollouts::ui::{router, UiState};
use support::fake_broker::Upstream;
use support::fake_kube::{fixture, set};
use support::world::*;

async fn get(w: &World, path: &str) -> (StatusCode, String, String) {
    let resp = router(w.ui.clone())
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 24)
        .await
        .unwrap();
    (
        status,
        content_type,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

#[tokio::test]
async fn the_static_files_are_served_with_their_types_and_load_nothing_from_elsewhere() {
    let w = World::new().await;
    for (path, ty) in [
        ("/ui/step.html", "text/html; charset=utf-8"),
        ("/ui/app.js", "text/javascript; charset=utf-8"),
        ("/ui/style.css", "text/css; charset=utf-8"),
    ] {
        let (status, content_type, body) = get(&w, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(content_type, ty, "{path}");
        // No URL of another site: the frame's CSP allows only its own base.
        // The one `http://` is the SVG namespace, which is never fetched.
        assert!(!body.contains("https://"), "{path}");
        assert_eq!(
            body.matches("http://").count(),
            body.matches("http://www.w3.org/2000/svg").count(),
            "{path}"
        );
        assert!(!body.contains("@import"), "{path}");
    }
    let (_, _, html) = get(&w, "/ui/step.html").await;
    // Scripts only by `src`, relative to the frame's own base; no handler
    // attributes; no `/ui/` path (the frame is served under core's path).
    assert_eq!(html.matches("<script").count(), 1);
    assert!(html.contains(r#"<script src="app.js" defer></script>"#));
    assert!(html.contains(r#"href="style.css""#));
    assert!(!html.contains(" on"), "no inline event handlers");
    assert!(!html.contains("/ui/"));
    let (_, _, js) = get(&w, "/ui/app.js").await;
    assert!(js.contains("fetch('api/data'"), "the data call is relative");
    assert!(!js.contains("localStorage") && !js.contains("document.cookie"));

    let (status, content_type, _) = get(&w, "/ui/other.html").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(content_type, "application/json");
}

#[tokio::test]
async fn the_page_serves_its_own_fonts_as_woff2() {
    let w = World::new().await;
    for (path, len) in [
        ("/ui/fonts/inter-latin-400-normal.woff2", 23_664),
        ("/ui/fonts/inter-latin-600-normal.woff2", 24_452),
        ("/ui/fonts/jetbrains-mono-latin-500-normal.woff2", 21_832),
    ] {
        let resp = router(w.ui.clone())
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert_eq!(resp.headers()["content-type"], "font/woff2", "{path}");
        assert_eq!(resp.headers()["cache-control"], "no-cache", "{path}");
        assert!(resp.headers().contains_key("etag"), "{path}");
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(body.len(), len, "{path}");
        assert_eq!(&body[..4], b"wOF2", "{path}");
    }
    let (status, _, _) = get(&w, "/ui/fonts/other.woff2").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_static_file_has_an_etag_and_a_matching_request_is_not_modified() {
    let w = World::new().await;
    let resp = router(w.ui.clone())
        .oneshot(Request::get("/ui/app.js").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["cache-control"], "no-cache");
    let tag = resp.headers()["etag"].to_str().unwrap().to_string();
    assert!(tag.starts_with('"') && tag.ends_with('"'), "{tag}");

    let again = router(w.ui.clone())
        .oneshot(
            Request::get("/ui/app.js")
                .header("if-none-match", &tag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(again.headers()["etag"], tag.as_str());
    let body = axum::body::to_bytes(again.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(body.is_empty());
}

#[tokio::test]
async fn data_while_the_gate_is_open_is_the_rollout_read_now() {
    let w = World::new().await;
    w.kube.put_rollout(canary());

    let (status, body) = w.data(Some(&context("open"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "live");
    assert_eq!(
        body["gate"],
        json!({ "state": "open", "resolved_at": null })
    );
    assert_eq!(
        body["dashboard_url"],
        format!("{DASHBOARD}/rollouts/rollout/{NS}/{NAME}")
    );
    let r = &body["rollout"];
    assert_eq!(r["strategy"], "canary");
    assert_eq!(r["phase"], "Progressing");
    assert_eq!(r["template_has_image"], true);
    assert_eq!(r["current_step_index"], 3);
    assert_eq!(r["weight"], 20);
    assert_eq!(r["weight_from_router"], false);
    assert_eq!(r["summary"], "step 4/8 · 20% · analysis running");
    assert_eq!(
        r["steps"],
        json!([
            { "kind": "set_weight", "weight": 5 },
            { "kind": "pause", "duration": "2m" },
            { "kind": "set_weight", "weight": 20 },
            { "kind": "analysis", "templates": ["success-rate", "p95-latency"] },
            { "kind": "pause", "duration": null },
            { "kind": "set_weight", "weight": 50 },
            { "kind": "pause", "duration": "300s" },
            { "kind": "set_weight", "weight": 100 }
        ])
    );
    // Its own AnalysisRun only (another Rollout's has the same hash label).
    let runs = r["analysis_runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["kind"], "Step");
    assert_eq!(runs[0]["step_index"], 3);
    let rate = &runs[0]["metrics"][0];
    assert_eq!(rate["name"], "success-rate");
    assert_eq!(rate["phase"], "Running");
    assert_eq!(rate["count"], 5);
    assert_eq!(rate["measured"], 3);
    assert_eq!(
        rate["threshold"],
        json!({ "op": ">=", "value": 0.99, "from": "success" })
    );
    let values: Vec<f64> = rate["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["number"].as_f64().unwrap())
        .collect();
    assert_eq!(values, [0.997, 0.996, 0.998]);
    assert_eq!(runs[0]["metrics"][1]["count"], 5, "a count written as text");
    // Revisions newest first, each with its images; the empty one left out.
    let revs: Vec<(String, String, String)> = r["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["revision"].as_str().unwrap().to_string(),
                v["role"].as_str().unwrap().to_string(),
                v["images"][0].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        revs,
        [
            ("14".into(), "canary".into(), IMAGE.into()),
            (
                "13".into(),
                "stable".into(),
                "ghcr.io/acme/payments-api:b81d0a2".into()
            ),
        ]
    );
}

#[tokio::test]
async fn an_analysis_run_the_list_misses_is_read_by_the_name_the_rollout_gives() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    let mut runs = fixture("analysisruns.json");
    set(&mut runs, "/items/0/metadata/labels", json!({}));
    w.kube.put_analysis_runs(runs);

    let (_, body) = w.data(Some(&context("open"))).await;
    assert_eq!(
        body["rollout"]["analysis_runs"][0]["name"],
        "payments-api-7c9e1a5b4d-14-3"
    );
    assert_eq!(
        w.kube
            .count("/apis/argoproj.io/v1alpha1/namespaces/payments/analysisruns/payments-api-7c9e1a5b4d-14-3"),
        1
    );
}

#[tokio::test]
async fn viewers_asking_while_a_read_runs_wait_for_it() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    w.fb.lock().upstream.insert(
        format!("/apis/argoproj.io/v1alpha1/namespaces/{NS}/rollouts/{NAME}"),
        Upstream::Delay(std::time::Duration::from_millis(300)),
    );
    let ctx = context("open");
    let (a, b, c) = tokio::join!(w.data(Some(&ctx)), w.data(Some(&ctx)), w.data(Some(&ctx)));
    for (status, body) in [a, b, c] {
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["rollout"]["weight"], 20);
    }
    assert_eq!(
        w.kube
            .count("/apis/argoproj.io/v1alpha1/namespaces/payments/rollouts/"),
        1
    );
}

#[tokio::test]
async fn viewers_polling_together_share_one_read() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    for _ in 0..3 {
        let (status, _) = w.data(Some(&context("open"))).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(
        w.kube
            .count("/apis/argoproj.io/v1alpha1/namespaces/payments/rollouts/"),
        1
    );
}

#[tokio::test]
async fn after_the_gate_resolves_the_data_is_the_snapshot_not_the_rollout_now() {
    let w = World::new().await;
    w.kube.put_rollout(healthy_new());
    w.wait();
    w.pass().await;
    assert_eq!(w.answers().len(), 1, "the plugin passed the gate");

    // A later deploy moves the Rollout on to revision 15.
    let mut later = canary();
    set(
        &mut later,
        "/metadata/annotations/rollout.argoproj.io~1revision",
        json!("15"),
    );
    w.kube.put_rollout(later);
    let reads_before = w.kube.lock().requests.len();

    let (status, body) = w.data(Some(&context("passed"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "snapshot");
    assert_eq!(body["final"], true);
    assert_eq!(body["gate"]["state"], "passed");
    assert_eq!(body["gate"]["resolved_at"], 1_764_842_400_000_i64);
    assert_eq!(body["rollout"]["revision"], "14");
    assert_eq!(body["rollout"]["phase"], "Healthy");
    assert_eq!(body["rollout"]["weight"], 100);
    assert_eq!(
        w.kube.lock().requests.len(),
        reads_before,
        "a resolved gate never reads the Rollout"
    );
}

#[tokio::test]
async fn a_gate_that_ended_elsewhere_shows_the_last_view_read_while_it_was_open() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    let (_, open) = w.data(Some(&context("open"))).await;
    assert_eq!(open["rollout"]["weight"], 20);

    // It expired, or someone cancelled the Run; the Rollout has moved
    // since.
    w.kube.put_rollout(healthy_new());
    for state in ["expired", "cancelled"] {
        let (_, body) = w.data(Some(&context(state))).await;
        assert_eq!(body["source"], "snapshot", "{state}");
        assert_eq!(body["gate"]["state"], state);
        assert_eq!(body["final"], false, "{state}");
        assert_eq!(body["rollout"]["weight"], 20, "{state}");
    }
}

#[tokio::test]
async fn a_gate_that_ended_with_nothing_kept_says_so_and_reads_nothing() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    let (status, body) = w.data(Some(&context("failed"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["source"], "none");
    assert_eq!(body["rollout"], Value::Null);
    assert!(w.kube.lock().requests.is_empty());
}

#[tokio::test]
async fn a_failed_read_answers_the_error_over_the_last_view() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    w.data(Some(&context("open"))).await;
    // The Rollout is deleted; the next read (past the cache) fails.
    w.kube.lock().rollouts.clear();
    tokio::time::sleep(scarab_plugin_argo_rollouts::ui::LIVE_CACHE_TTL).await;

    let (status, body) = w.data(Some(&context("open"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["error"],
        format!("Rollout `{NS}/{NAME}` was not found")
    );
    assert_eq!(body["rollout"]["weight"], 20, "the last view stays");
}

#[tokio::test]
async fn a_failed_read_tells_the_viewer_its_status_not_the_upstream_body() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    w.fb.lock().upstream.insert(
        format!("/apis/argoproj.io/v1alpha1/namespaces/{NS}/rollouts/{NAME}"),
        Upstream::Status(403),
    );
    let (status, body) = w.data(Some(&context("open"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["error"],
        format!("cannot read Rollout `{NS}/{NAME}`: the broker answered 403")
    );
    assert!(!body.to_string().contains("upstream 403"), "{body}");
}

#[tokio::test]
async fn without_a_dashboard_url_there_is_no_link() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    let ui = UiState::new(w.broker.clone(), w.snapshots.clone(), None);
    let resp = router(ui)
        .oneshot(
            Request::get("/ui/api/data")
                .header(
                    scarab_plugin_argo_rollouts::ui::FRAME_CONTEXT_HEADER,
                    encode(&context("open")),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["dashboard_url"], Value::Null);
    assert!(body["rollout"].is_object());
}

#[tokio::test]
async fn a_missing_or_unreadable_context_is_refused() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    let mut v2 = context("open");
    v2["v"] = json!(2);
    let mut no_run = context("open");
    no_run.as_object_mut().unwrap().remove("run");
    for header in [
        None,
        Some("not base64url!".to_string()),
        Some(encode(&json!("a string"))),
        Some(encode(&v2)),
        Some(encode(&no_run)),
        Some("A".repeat(64 * 1024)),
    ] {
        let (status, body) = w.data_raw(header.as_deref()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{header:?}: {body}");
        assert!(body["error"].is_string());
    }
    assert!(w.kube.lock().requests.is_empty());
}

#[tokio::test]
async fn a_context_without_the_gates_inputs_is_not_found() {
    let w = World::new().await;
    w.kube.put_rollout(canary());
    let mut not_reached = context("not_reached");
    not_reached["gate"]
        .as_object_mut()
        .unwrap()
        .remove("inputs");
    let mut run_panel = context("open");
    run_panel["point"] = json!("run_panel");
    let mut no_gate = context("open");
    no_gate.as_object_mut().unwrap().remove("gate");
    let mut bad_name = context("open");
    bad_name["gate"]["inputs"]["rollout"] = json!("../secrets");
    let mut omitted = context("open");
    omitted["gate"].as_object_mut().unwrap().remove("inputs");
    omitted["gate"]["inputs_omitted"] = json!(true);
    for ctx in [not_reached, run_panel, no_gate, bad_name, omitted.clone()] {
        let (status, body) = w.data(Some(&ctx)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{ctx}: {body}");
    }
    let (_, body) = w.data(Some(&omitted)).await;
    assert!(
        body["error"].as_str().unwrap().contains("size limit"),
        "{body}"
    );
    assert!(w.kube.lock().requests.is_empty());
}

#[tokio::test]
async fn a_rollout_outside_allowed_namespaces_is_refused_before_any_read() {
    let w = World::with_namespaces(Namespaces::only(["checkout"])).await;
    w.kube.put_rollout(canary());
    for state in ["open", "passed"] {
        let (status, body) = w.data(Some(&context(state))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{state}: {body}");
        assert_eq!(
            body["error"],
            format!("`namespace` `{NS}` is not in this installation's ALLOWED_NAMESPACES")
        );
    }
    assert!(w.kube.lock().requests.is_empty());
}

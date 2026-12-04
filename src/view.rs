//! What the page shows of one Rollout ([`RolloutView`]), built from what the
//! Kubernetes API said: the Rollout, its AnalysisRuns and its ReplicaSets.
//! A pure function of those objects, so it is the same whether the page
//! asks while the gate waits or the gate pass keeps it as the snapshot taken
//! at resolution.
//!
//! [`progress_line`] is the one-line summary the gate note carries
//! (`step 4/8 · 20% · analysis running`), built from the Rollout alone.
//!
//! Every text a view carries is cut ([`MAX_MESSAGE_BYTES`],
//! [`MAX_TEXT_BYTES`]) and every list kept short ([`MAX_ITEMS`],
//! [`MAX_STEPS`]): a view is kept in memory and on disk for each wait, and
//! the cluster decides how long its strings are.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::kube::{
    AnalysisRun, Measurement, ReplicaSet, Rollout, ROLLOUT_TYPE_LABEL, STEP_INDEX_LABEL,
};

/// The most AnalysisRuns a view carries (the newest).
pub const MAX_ANALYSIS_RUNS: usize = 6;
/// The most measurements a metric carries (the newest).
pub const MAX_MEASUREMENTS: usize = 20;
/// The most revisions a view carries (the newest).
pub const MAX_REVISIONS: usize = 5;
/// The most bytes of a message, a condition or an image a view carries.
pub const MAX_MESSAGE_BYTES: usize = 1024;
/// The most bytes of any other text a view carries (a name, a value, a
/// hash).
pub const MAX_TEXT_BYTES: usize = 256;
/// The most items of a list a view carries: images, metrics, templates,
/// pause conditions.
pub const MAX_ITEMS: usize = 32;
/// The most canary steps a view carries.
pub const MAX_STEPS: usize = 64;

/// At most `max` bytes of `s`, cut at a character boundary, with `…` when
/// cut.
fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// A name, a value or a hash, cut to [`MAX_TEXT_BYTES`].
fn text(s: &str) -> String {
    clip(s, MAX_TEXT_BYTES)
}

/// A message, a condition or an image, cut to [`MAX_MESSAGE_BYTES`].
fn long_text(s: &str) -> String {
    clip(s, MAX_MESSAGE_BYTES)
}

/// At most [`MAX_ITEMS`] of `items`, each cut with `cut`.
fn short_list(items: &[String], cut: fn(&str) -> String) -> Vec<String> {
    items
        .iter()
        .take(MAX_ITEMS)
        .map(|i| cut(i.as_str()))
        .collect()
}

/// One canary step of `spec.strategy.canary.steps`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Step {
    /// `setWeight`: send this share of traffic to the new revision.
    SetWeight { weight: i64 },
    /// `pause`: wait `duration`, or until someone promotes it when absent.
    Pause { duration: Option<String> },
    /// `analysis`: run these AnalysisTemplates and wait for the result.
    Analysis { templates: Vec<String> },
    /// Any other step (`experiment`, `setCanaryScale`, `setHeaderRoute`,
    /// `setMirrorRoute`, `plugin`), by its key.
    Other { name: String },
}

impl Step {
    /// Read one raw step object.
    pub fn from_spec(raw: &Value) -> Step {
        if let Some(w) = raw.get("setWeight").and_then(Value::as_i64) {
            return Step::SetWeight { weight: w };
        }
        if let Some(p) = raw.get("pause") {
            return Step::Pause {
                duration: p.get("duration").and_then(duration_text),
            };
        }
        if let Some(a) = raw.get("analysis") {
            let templates = a
                .get("templates")
                .and_then(Value::as_array)
                .map(|ts| {
                    ts.iter()
                        .filter_map(|t| t.get("templateName").and_then(Value::as_str))
                        .take(MAX_ITEMS)
                        .map(text)
                        .collect()
                })
                .unwrap_or_default();
            return Step::Analysis { templates };
        }
        let name = raw
            .as_object()
            .and_then(|o| o.keys().next().map(|k| text(k.as_str())))
            .unwrap_or_else(|| "step".into());
        Step::Other { name }
    }
}

/// A pause duration as text: Argo takes an int (seconds) or a string
/// (`30s`, `5m`, `1h`).
fn duration_text(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => n.as_i64().map(|s| format!("{s}s")),
        Value::String(s) if !s.trim().is_empty() => Some(text(s.trim())),
        _ => None,
    }
}

/// The pause condition a Rollout is held by.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PauseView {
    pub reason: String,
    pub since: Option<String>,
}

/// A threshold read from a metric's condition, when the condition is a
/// plain comparison of the result with a number (`result[0] >= 0.95`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Threshold {
    /// `>=`, `<=`, `>`, `<` or `==`.
    pub op: String,
    pub value: f64,
    /// `success` when it is read from `successCondition` (a good value
    /// satisfies it), `failure` from `failureCondition` (a bad one does).
    pub from: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeasurementView {
    /// `Successful` | `Failed` | `Error` | `Inconclusive` | `Running`.
    pub phase: String,
    /// What the provider returned, as Argo stored it.
    pub value: Option<String>,
    /// The value as a number, when it reads as one (`0.99`, `[0.99]`).
    pub number: Option<f64>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricView {
    pub name: String,
    pub phase: String,
    pub success_condition: Option<String>,
    pub failure_condition: Option<String>,
    pub threshold: Option<Threshold>,
    /// How many measurements the metric takes, when it says (`count`).
    pub count: Option<i64>,
    pub measured: i64,
    pub measurements: Vec<MeasurementView>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalysisRunView {
    pub name: String,
    /// `Step`, `Background`, `PrePromotion`, `PostPromotion`, if labelled.
    pub kind: Option<String>,
    /// The canary step it belongs to (0-based), if labelled.
    pub step_index: Option<i64>,
    pub phase: String,
    pub message: Option<String>,
    pub metrics: Vec<MetricView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevisionView {
    pub revision: Option<String>,
    pub pod_template_hash: String,
    pub images: Vec<String>,
    pub replicas: i64,
    pub ready_replicas: i64,
    /// `stable`, `canary`, `active`, `preview`, or `old`.
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlueGreenView {
    pub active_hash: String,
    pub preview_hash: String,
    pub active_revision: Option<String>,
    pub preview_revision: Option<String>,
    pub auto_promotion: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplicaCounts {
    pub desired: Option<i64>,
    pub current: i64,
    pub updated: i64,
    pub ready: i64,
    pub available: i64,
}

/// What the page shows of one Rollout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutView {
    pub namespace: String,
    pub name: String,
    /// The image the gate waits for.
    pub image: String,
    /// `canary`, `blue_green` or `unknown`.
    pub strategy: String,
    pub phase: String,
    pub message: Option<String>,
    pub aborted: bool,
    /// Argo reports the spec invalid (an `InvalidSpec` condition): the gate
    /// fails on it. Absent from a snapshot kept before this field existed.
    #[serde(default)]
    pub invalid_spec: bool,
    /// The Rollout's own revision number (its annotation).
    pub revision: Option<String>,
    /// Does the pod template carry `image`?
    pub template_has_image: bool,
    pub template_images: Vec<String>,
    /// Does the status describe the current spec?
    pub generation_observed: bool,
    pub current_pod_hash: String,
    pub stable_pod_hash: String,
    pub steps: Vec<Step>,
    /// 0-based; equals `steps.len()` when every step is done.
    pub current_step_index: Option<i64>,
    /// The share of traffic, in percent, on the current pod template's
    /// revision.
    pub weight: i64,
    /// `true` when `weight` comes from the traffic router's own report,
    /// `false` when it is the step's `setWeight` (no traffic routing: Argo
    /// approximates it by replica counts).
    pub weight_from_router: bool,
    pub paused: bool,
    pub pause_conditions: Vec<PauseView>,
    pub blue_green: Option<BlueGreenView>,
    pub replicas: ReplicaCounts,
    pub analysis_runs: Vec<AnalysisRunView>,
    pub revisions: Vec<RevisionView>,
    /// The line the gate note carries.
    pub summary: String,
}

/// Does `images` hold `wanted`, compared as references ([`normalize_image`])?
pub fn carries_image(images: &[String], wanted: &str) -> bool {
    let wanted = normalize_image(wanted);
    images.iter().any(|i| normalize_image(i) == wanted)
}

/// An image reference in one spelling: Docker Hub's implied registry and
/// `library/` namespace made explicit, and `:latest` added to a reference
/// without a tag or digest. `nginx`, `docker.io/nginx:latest` and
/// `docker.io/library/nginx:latest` are one image.
pub fn normalize_image(image: &str) -> String {
    let image = image.trim();
    let (name, digest) = match image.split_once('@') {
        Some((n, d)) => (n, Some(d)),
        None => (image, None),
    };
    // A tag is after the last `:` that comes after the last `/`.
    let slash = name.rfind('/').map(|i| i + 1).unwrap_or(0);
    let (repo, tag) = match name[slash..].rfind(':') {
        Some(i) => (&name[..slash + i], Some(&name[slash + i + 1..])),
        None => (name, None),
    };
    let first = repo.split('/').next().unwrap_or("");
    let has_registry =
        repo.contains('/') && (first.contains('.') || first.contains(':') || first == "localhost");
    let mut repo = if has_registry {
        repo.to_string()
    } else {
        format!("docker.io/{repo}")
    };
    if let Some(rest) = repo.strip_prefix("docker.io/") {
        if !rest.contains('/') {
            repo = format!("docker.io/library/{rest}");
        }
    }
    let repo = repo.to_ascii_lowercase();
    match (tag, digest) {
        (_, Some(d)) => match tag {
            Some(t) => format!("{repo}:{t}@{d}"),
            None => format!("{repo}@{d}"),
        },
        (Some(t), None) => format!("{repo}:{t}"),
        (None, None) => format!("{repo}:latest"),
    }
}

/// The share of traffic on the current pod template's revision, as Argo
/// computes it: 0 when aborted; 100 when it is the stable revision; the
/// router's reported weight with traffic routing; otherwise the
/// `setWeight` of the current step or the last one before it, or 100 when
/// every step is done (Argo's `GetCurrentSetWeight`). A blue-green Rollout
/// sends no traffic to its preview: 0 until promoted.
pub fn current_weight(r: &Rollout) -> (i64, bool) {
    let s = &r.status;
    if s.abort {
        return (0, false);
    }
    if !s.current_pod_hash.is_empty() && s.current_pod_hash == s.stable_rs {
        return (100, false);
    }
    if r.spec.strategy.canary.is_none() {
        return (0, false);
    }
    if let Some(w) = &s.canary.weights {
        if w.canary.pod_template_hash.is_empty() || w.canary.pod_template_hash == s.current_pod_hash
        {
            return (w.canary.weight.clamp(0, 100), true);
        }
    }
    let steps = r.canary_steps();
    let index = s.current_step_index.unwrap_or(0).max(0) as usize;
    if index >= steps.len() {
        return (100, false);
    }
    for step in steps[..=index].iter().rev() {
        if let Some(w) = step.get("setWeight").and_then(Value::as_i64) {
            return (w.clamp(0, 100), false);
        }
    }
    (0, false)
}

/// A measurement's value as a number: `0.99`, `[0.99]` or `[0.99, 0.98]`
/// (the first).
pub fn measurement_number(value: &str) -> Option<f64> {
    let v = value.trim();
    let v = v.strip_prefix('[').unwrap_or(v);
    let v = v.strip_suffix(']').unwrap_or(v);
    let first = v.split(',').next()?.trim();
    let n: f64 = first.parse().ok()?;
    n.is_finite().then_some(n)
}

/// A threshold from a condition that is a plain comparison of `result` (or
/// `result[0]`) with a number. Anything else (`len(result) == 0`, two
/// clauses) has none, and the page shows the condition's text instead.
pub fn parse_threshold(condition: &str, from: &str) -> Option<Threshold> {
    let c = condition.trim();
    let rest = c.strip_prefix("result")?;
    let rest = rest.strip_prefix("[0]").unwrap_or(rest).trim_start();
    let op = [">=", "<=", "==", ">", "<"]
        .into_iter()
        .find(|op| rest.starts_with(op))?;
    let number: f64 = rest[op.len()..].trim().parse().ok()?;
    number.is_finite().then(|| Threshold {
        op: op.to_string(),
        value: number,
        from: from.to_string(),
    })
}

fn int_or_string(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `s` trimmed and cut to [`MAX_TEXT_BYTES`], or `None` when empty.
fn non_empty(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| text(s))
}

/// A message trimmed and cut to [`MAX_MESSAGE_BYTES`], or `None` when
/// empty.
fn message(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| long_text(s))
}

fn measurement_view(m: &Measurement) -> MeasurementView {
    MeasurementView {
        phase: text(&m.phase),
        number: m.value.as_deref().and_then(measurement_number),
        value: m.value.as_deref().map(text),
        finished_at: m.finished_at.as_deref().map(text),
    }
}

/// One AnalysisRun as the page shows it.
pub fn analysis_run_view(run: &AnalysisRun) -> AnalysisRunView {
    let metrics = run
        .spec
        .metrics
        .iter()
        .take(MAX_ITEMS)
        .map(|metric| {
            let result = run
                .status
                .metric_results
                .iter()
                .find(|r| r.name == metric.name);
            let measurements: Vec<MeasurementView> = result
                .map(|r| {
                    let skip = r.measurements.len().saturating_sub(MAX_MEASUREMENTS);
                    r.measurements[skip..]
                        .iter()
                        .map(measurement_view)
                        .collect()
                })
                .unwrap_or_default();
            let threshold = metric
                .success_condition
                .as_deref()
                .and_then(|c| parse_threshold(c, "success"))
                .or_else(|| {
                    metric
                        .failure_condition
                        .as_deref()
                        .and_then(|c| parse_threshold(c, "failure"))
                });
            MetricView {
                name: text(&metric.name),
                phase: result
                    .and_then(|r| non_empty(&r.phase))
                    .unwrap_or_else(|| "Pending".into()),
                success_condition: metric.success_condition.as_deref().map(long_text),
                failure_condition: metric.failure_condition.as_deref().map(long_text),
                threshold,
                count: metric.count.as_ref().and_then(int_or_string),
                measured: result
                    .map(|r| r.count.max(r.measurements.len() as i64))
                    .unwrap_or(0),
                measurements,
                message: result.and_then(|r| message(&r.message)),
            }
        })
        .collect();
    AnalysisRunView {
        name: text(&run.metadata.name),
        kind: run
            .metadata
            .labels
            .get(ROLLOUT_TYPE_LABEL)
            .map(|k| text(k.as_str())),
        step_index: run
            .metadata
            .labels
            .get(STEP_INDEX_LABEL)
            .and_then(|s| s.parse().ok()),
        phase: non_empty(&run.status.phase).unwrap_or_else(|| "Pending".into()),
        message: message(&run.status.message),
        metrics,
    }
}

fn revision_number(r: &Option<String>) -> i64 {
    r.as_deref().and_then(|r| r.parse().ok()).unwrap_or(-1)
}

/// The Rollout's ReplicaSets as revisions, newest first: those with Pods or
/// a role, at most [`MAX_REVISIONS`].
pub fn revisions(r: &Rollout, replica_sets: &[ReplicaSet]) -> Vec<RevisionView> {
    let s = &r.status;
    let blue_green = r.spec.strategy.blue_green.is_some();
    let mut out: Vec<RevisionView> = replica_sets
        .iter()
        .map(|rs| {
            let hash = rs.pod_template_hash().to_string();
            let role = if blue_green && !hash.is_empty() && hash == s.blue_green.active_selector {
                "active"
            } else if blue_green && !hash.is_empty() && hash == s.blue_green.preview_selector {
                "preview"
            } else if !hash.is_empty() && hash == s.stable_rs {
                "stable"
            } else if !hash.is_empty() && hash == s.current_pod_hash {
                "canary"
            } else {
                "old"
            };
            RevisionView {
                revision: rs.metadata.revision().map(text),
                pod_template_hash: text(&hash),
                images: short_list(&rs.spec.template.spec.images(), long_text),
                replicas: rs.status.replicas,
                ready_replicas: rs.status.ready_replicas,
                role: role.to_string(),
            }
        })
        .filter(|v| v.role != "old" || v.replicas > 0)
        .collect();
    out.sort_by_key(|v| std::cmp::Reverse(revision_number(&v.revision)));
    out.truncate(MAX_REVISIONS);
    out
}

/// The step the Rollout is at, when it is a canary with one.
fn current_step(r: &Rollout) -> Option<(usize, Step)> {
    let steps = r.canary_steps();
    let index = r.status.current_step_index?.max(0) as usize;
    steps.get(index).map(|s| (index, Step::from_spec(s)))
}

/// The first 10 characters of a hash, cut at a character boundary: the
/// selector is whatever the cluster wrote, not always ASCII.
fn short_hash(h: &str) -> &str {
    match h.char_indices().nth(10) {
        Some((end, _)) => &h[..end],
        None => h,
    }
}

/// The one line the gate note carries while the gate waits, from the
/// Rollout alone: `step 4/8 · 20% · analysis running`.
pub fn progress_line(r: &Rollout) -> String {
    let s = &r.status;
    let mut parts: Vec<String> = Vec::new();
    if r.spec.strategy.blue_green.is_some() {
        parts.push("blue-green".into());
        if !s.blue_green.active_selector.is_empty() {
            parts.push(format!(
                "active {}",
                short_hash(&s.blue_green.active_selector)
            ));
        }
        if !s.blue_green.preview_selector.is_empty()
            && s.blue_green.preview_selector != s.blue_green.active_selector
        {
            parts.push(format!(
                "preview {}",
                short_hash(&s.blue_green.preview_selector)
            ));
        }
    } else {
        let steps = r.canary_steps();
        if !steps.is_empty() {
            match s.current_step_index {
                Some(i) if i as usize >= steps.len() => {
                    parts.push(format!("all {} steps done", steps.len()))
                }
                i => parts.push(format!(
                    "step {}/{}",
                    i.unwrap_or(0).max(0) + 1,
                    steps.len()
                )),
            }
        }
        parts.push(format!("{}%", current_weight(r).0));
    }
    parts.push(state_words(r));
    parts.join(" · ")
}

/// What the Rollout is doing, in a few words.
fn state_words(r: &Rollout) -> String {
    let s = &r.status;
    if s.abort {
        return "aborted".into();
    }
    if s.phase == "Degraded" {
        return "Degraded".into();
    }
    let running = |run: &Option<crate::kube::RunRef>| {
        run.as_ref()
            .is_some_and(|r| matches!(r.status.as_str(), "Running" | "Pending" | ""))
    };
    if let Some(p) = s.pause_conditions.first() {
        return match p.reason.as_str() {
            "AnalysisRunInconclusive" => "paused: analysis inconclusive".into(),
            "InconclusiveExperiment" => "paused: experiment inconclusive".into(),
            "BlueGreenPause" => "paused until promoted".into(),
            _ => match current_step(r) {
                Some((_, Step::Pause { duration: Some(d) })) => format!("paused {d}"),
                Some((_, Step::Pause { duration: None })) => "paused until promoted".into(),
                _ => "paused".into(),
            },
        };
    }
    if s.controller_pause || r.spec.paused {
        return "paused".into();
    }
    if running(&s.canary.current_step_analysis_run_status)
        || running(&s.blue_green.pre_promotion_analysis_run_status)
        || running(&s.blue_green.post_promotion_analysis_run_status)
    {
        return "analysis running".into();
    }
    if matches!(current_step(r), Some((_, Step::Analysis { .. }))) {
        return "analysis starting".into();
    }
    match s.phase.as_str() {
        "" => "progressing".into(),
        "Progressing" => {
            if s.replicas > 0 {
                format!(
                    "progressing · {}/{} pods updated",
                    s.updated_replicas,
                    r.spec.replicas.unwrap_or(s.replicas)
                )
            } else {
                "progressing".into()
            }
        }
        other => other.to_string(),
    }
}

/// Build the view of `r` for a gate waiting on `image`.
pub fn rollout_view(
    r: &Rollout,
    image: &str,
    analysis_runs: &[AnalysisRun],
    replica_sets: &[ReplicaSet],
) -> RolloutView {
    let s = &r.status;
    let template_images = r.template_images();
    let (weight, weight_from_router) = current_weight(r);
    let strategy = if r.spec.strategy.canary.is_some() {
        "canary"
    } else if r.spec.strategy.blue_green.is_some() {
        "blue_green"
    } else {
        "unknown"
    };
    let revisions = revisions(r, replica_sets);
    let revision_of = |hash: &str| {
        replica_sets
            .iter()
            .find(|rs| !hash.is_empty() && rs.pod_template_hash() == hash)
            .and_then(|rs| rs.metadata.revision().map(text))
    };
    let blue_green = r.spec.strategy.blue_green.as_ref().map(|bg| BlueGreenView {
        active_hash: text(&s.blue_green.active_selector),
        preview_hash: text(&s.blue_green.preview_selector),
        active_revision: revision_of(&s.blue_green.active_selector),
        preview_revision: revision_of(&s.blue_green.preview_selector),
        auto_promotion: bg.auto_promotion_enabled.unwrap_or(true),
    });
    let skip = analysis_runs.len().saturating_sub(MAX_ANALYSIS_RUNS);
    RolloutView {
        namespace: text(&r.metadata.namespace),
        name: text(&r.metadata.name),
        image: long_text(image),
        strategy: strategy.to_string(),
        phase: non_empty(&s.phase).unwrap_or_else(|| "Progressing".into()),
        message: message(&s.message),
        aborted: s.abort,
        invalid_spec: r.invalid_spec().is_some(),
        revision: r.metadata.revision().map(text),
        template_has_image: carries_image(&template_images, image),
        template_images: short_list(&template_images, long_text),
        generation_observed: r.generation_observed(),
        current_pod_hash: text(&s.current_pod_hash),
        stable_pod_hash: text(&s.stable_rs),
        steps: r
            .canary_steps()
            .iter()
            .take(MAX_STEPS)
            .map(Step::from_spec)
            .collect(),
        current_step_index: s.current_step_index,
        weight,
        weight_from_router,
        paused: !s.pause_conditions.is_empty() || s.controller_pause || r.spec.paused,
        pause_conditions: s
            .pause_conditions
            .iter()
            .take(MAX_ITEMS)
            .map(|p| PauseView {
                reason: text(&p.reason),
                since: p.start_time.as_deref().map(text),
            })
            .collect(),
        blue_green,
        replicas: ReplicaCounts {
            desired: r.spec.replicas,
            current: s.replicas,
            updated: s.updated_replicas,
            ready: s.ready_replicas,
            available: s.available_replicas,
        },
        analysis_runs: analysis_runs[skip..]
            .iter()
            .map(analysis_run_view)
            .collect(),
        revisions,
        summary: long_text(&progress_line(r)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn steps_are_read_by_their_one_key() {
        assert_eq!(
            Step::from_spec(&json!({ "setWeight": 20 })),
            Step::SetWeight { weight: 20 }
        );
        assert_eq!(
            Step::from_spec(&json!({ "pause": {} })),
            Step::Pause { duration: None }
        );
        assert_eq!(
            Step::from_spec(&json!({ "pause": { "duration": 30 } })),
            Step::Pause {
                duration: Some("30s".into())
            }
        );
        assert_eq!(
            Step::from_spec(&json!({ "pause": { "duration": "5m" } })),
            Step::Pause {
                duration: Some("5m".into())
            }
        );
        assert_eq!(
            Step::from_spec(
                &json!({ "analysis": { "templates": [{ "templateName": "success-rate" }] } })
            ),
            Step::Analysis {
                templates: vec!["success-rate".into()]
            }
        );
        assert_eq!(
            Step::from_spec(&json!({ "setCanaryScale": { "replicas": 2 } })),
            Step::Other {
                name: "setCanaryScale".into()
            }
        );
    }

    #[test]
    fn measurements_and_conditions_read_as_numbers_when_they_are_plain() {
        assert_eq!(measurement_number("0.997"), Some(0.997));
        assert_eq!(measurement_number("[0.98]"), Some(0.98));
        assert_eq!(measurement_number("[0.98, 0.97]"), Some(0.98));
        assert_eq!(measurement_number("[]"), None);
        assert_eq!(measurement_number("NaN"), None);
        let t = parse_threshold("result[0] >= 0.95", "success").unwrap();
        assert_eq!((t.op.as_str(), t.value), (">=", 0.95));
        let t = parse_threshold("result < 300", "failure").unwrap();
        assert_eq!(
            (t.op.as_str(), t.value, t.from.as_str()),
            ("<", 300.0, "failure")
        );
        assert_eq!(parse_threshold("len(result) == 0", "success"), None);
        assert_eq!(
            parse_threshold("result[0] >= 0.9 && result[0] < 2", "success"),
            None
        );
    }

    #[test]
    fn image_references_compare_in_one_spelling() {
        assert!(carries_image(
            &["nginx".into()],
            "docker.io/library/nginx:latest"
        ));
        assert!(carries_image(
            &["ghcr.io/acme/web:1.4.2".into()],
            "ghcr.io/acme/web:1.4.2"
        ));
        assert!(!carries_image(
            &["ghcr.io/acme/web:1.4.1".into()],
            "ghcr.io/acme/web:1.4.2"
        ));
        assert!(carries_image(
            &["localhost:5000/web:2".into()],
            "localhost:5000/web:2"
        ));
    }

    #[test]
    fn a_view_cuts_what_the_cluster_writes_long() {
        let containers: Vec<Value> = (0..100)
            .map(|i| json!({ "name": format!("c{i}"), "image": format!("img-{i}:{}", "t".repeat(2000)) }))
            .collect();
        let r: Rollout = serde_json::from_value(json!({
            "metadata": { "name": "web", "namespace": "payments" },
            "spec": { "template": { "spec": { "containers": containers } } },
            "status": { "message": "é".repeat(5000), "phase": "P".repeat(5000) }
        }))
        .unwrap();
        let v = rollout_view(&r, "web:1", &[], &[]);
        assert_eq!(v.template_images.len(), MAX_ITEMS);
        assert!(v.template_images[0].len() <= MAX_MESSAGE_BYTES + '…'.len_utf8());
        assert!(v.message.as_ref().unwrap().len() <= MAX_MESSAGE_BYTES + '…'.len_utf8());
        assert!(v.phase.len() <= MAX_TEXT_BYTES + '…'.len_utf8());
        assert_eq!(clip("aé", 2), "a…");
    }

    #[test]
    fn a_short_hash_is_cut_at_a_character_boundary() {
        assert_eq!(short_hash("7c9e1a5b4d2f"), "7c9e1a5b4d");
        assert_eq!(short_hash("5d7f"), "5d7f");
        // Kept by characters, not bytes: a cut at byte 10 keeps five
        // characters of the first and falls inside one of the second.
        assert_eq!(short_hash(&"é".repeat(11)), "é".repeat(10));
        assert_eq!(
            short_hash(&format!("a{}", "é".repeat(10))),
            format!("a{}", "é".repeat(9))
        );
        let r: Rollout = serde_json::from_value(json!({
            "metadata": { "name": "web", "namespace": "payments" },
            "spec": { "strategy": { "blueGreen": { "activeService": "web" } } },
            "status": { "blueGreen": { "activeSelector": format!("ab{}", "€".repeat(10)), "previewSelector": "€" } }
        }))
        .unwrap();
        let line = progress_line(&r);
        assert!(
            line.contains(&format!("active ab{} ·", "€".repeat(8))),
            "{line}"
        );
    }
}

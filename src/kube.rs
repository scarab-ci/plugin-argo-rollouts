//! The Kubernetes objects this plugin reads, as the API server serves them:
//! an Argo Rollout, its AnalysisRuns and its ReplicaSets. Only the fields
//! the plugin uses are typed, every one optional or defaulted, and unknown
//! fields are ignored, so a newer Argo Rollouts (or an older one without a
//! field) still decodes.
//!
//! The shapes follow Argo Rollouts' `pkg/apis/rollouts/v1alpha1/types.go`
//! (v1.6-v1.8) and `apps/v1` ReplicaSet. Two fields are not what they look
//! like: `status.observedGeneration` is a string (the generation number,
//! written as text), and `status.stableRS` keeps its capitals.
//!
//! An explicit `null` is read as an absent field ([`decode`]): the API
//! server writes `null` for some empty lists, and a defaulted field takes
//! only an absent one.
//!
//! [`read_rollout`], [`read_analysis_runs`] and [`read_replica_sets`] read
//! them through the broker, each a path of a `manifest.json` read rule.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::broker::{encode_component, Broker, BrokerError};

/// The annotation Argo Rollouts keeps a Rollout's (and each ReplicaSet's)
/// revision number in.
pub const REVISION_ANNOTATION: &str = "rollout.argoproj.io/revision";
/// The label Argo Rollouts puts on each ReplicaSet and AnalysisRun of a
/// Rollout: the pod-template hash it belongs to.
pub const POD_TEMPLATE_HASH_LABEL: &str = "rollouts-pod-template-hash";
/// The label naming what started an AnalysisRun (`Step`, `Background`,
/// `PrePromotion`, `PostPromotion`).
pub const ROLLOUT_TYPE_LABEL: &str = "rollout-type";
/// The label naming the canary step an AnalysisRun belongs to.
pub const STEP_INDEX_LABEL: &str = "step-index";
/// The condition Argo Rollouts sets when it cannot run a Rollout's spec.
pub const INVALID_SPEC_CONDITION: &str = "InvalidSpec";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ObjectMeta {
    pub name: String,
    pub namespace: String,
    pub generation: i64,
    pub resource_version: String,
    pub creation_timestamp: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    pub owner_references: Vec<OwnerReference>,
}

impl ObjectMeta {
    /// Is it owned by the Rollout named `name`?
    pub fn owned_by_rollout(&self, name: &str) -> bool {
        self.owner_references
            .iter()
            .any(|o| o.kind == "Rollout" && o.name == name)
    }

    /// Its `rollout.argoproj.io/revision`, if set.
    pub fn revision(&self) -> Option<&str> {
        self.annotations
            .get(REVISION_ANNOTATION)
            .map(String::as_str)
            .filter(|r| !r.is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OwnerReference {
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct List<T> {
    pub items: Vec<T>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PodTemplate {
    pub metadata: ObjectMeta,
    pub spec: PodSpec,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PodSpec {
    pub containers: Vec<Container>,
    pub init_containers: Vec<Container>,
}

impl PodSpec {
    /// Every image its containers and init containers name, in order.
    pub fn images(&self) -> Vec<String> {
        self.containers
            .iter()
            .chain(&self.init_containers)
            .map(|c| c.image.clone())
            .filter(|i| !i.is_empty())
            .collect()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Container {
    pub name: String,
    pub image: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LabelSelector {
    pub match_labels: BTreeMap<String, String>,
    pub match_expressions: Vec<Value>,
}

// ---------------------------------------------------------------- Rollout

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Rollout {
    pub metadata: ObjectMeta,
    pub spec: RolloutSpec,
    pub status: RolloutStatus,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RolloutSpec {
    pub replicas: Option<i64>,
    pub selector: LabelSelector,
    /// Absent when the Rollout takes its template from a Deployment.
    pub template: Option<PodTemplate>,
    pub workload_ref: Option<Value>,
    pub strategy: Strategy,
    pub paused: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Strategy {
    pub canary: Option<CanaryStrategy>,
    pub blue_green: Option<BlueGreenStrategy>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CanaryStrategy {
    /// Each step is an object with one key (`setWeight`, `pause`,
    /// `analysis`, `experiment`, `setCanaryScale`, …); kept raw and read by
    /// [`crate::view::Step::from_spec`], so a step kind this plugin does not
    /// know is shown by name rather than failing the whole Rollout.
    pub steps: Vec<Value>,
    pub traffic_routing: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BlueGreenStrategy {
    pub active_service: String,
    pub preview_service: Option<String>,
    pub auto_promotion_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RolloutStatus {
    pub abort: bool,
    pub aborted_at: Option<String>,
    /// `Healthy` | `Progressing` | `Paused` | `Degraded`.
    pub phase: String,
    pub message: String,
    /// The hash of the pod template in `spec`, once the controller has read
    /// it.
    pub current_pod_hash: String,
    /// The hash of the ReplicaSet that takes stable traffic.
    #[serde(rename = "stableRS")]
    pub stable_rs: String,
    /// Can equal the number of steps: every step is done.
    pub current_step_index: Option<i64>,
    /// The generation the status describes. A string in Argo Rollouts;
    /// read as either.
    pub observed_generation: Option<Value>,
    pub pause_conditions: Vec<PauseCondition>,
    pub controller_pause: bool,
    pub canary: CanaryStatus,
    pub blue_green: BlueGreenStatus,
    pub replicas: i64,
    pub updated_replicas: i64,
    pub ready_replicas: i64,
    pub available_replicas: i64,
    pub conditions: Vec<Condition>,
}

impl RolloutStatus {
    /// The generation it describes, if it says one as a number.
    pub fn observed_generation(&self) -> Option<i64> {
        match self.observed_generation.as_ref()? {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PauseCondition {
    /// `CanaryPauseStep` | `BlueGreenPause` | `AnalysisRunInconclusive` |
    /// `InconclusiveExperiment`.
    pub reason: String,
    pub start_time: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CanaryStatus {
    /// Set only with traffic routing.
    pub weights: Option<TrafficWeights>,
    pub current_step_analysis_run_status: Option<RunRef>,
    pub current_background_analysis_run_status: Option<RunRef>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BlueGreenStatus {
    pub active_selector: String,
    pub preview_selector: String,
    pub pre_promotion_analysis_run_status: Option<RunRef>,
    pub post_promotion_analysis_run_status: Option<RunRef>,
}

/// A Rollout's pointer to one of its AnalysisRuns.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RunRef {
    pub name: String,
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrafficWeights {
    pub canary: WeightDestination,
    pub stable: WeightDestination,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WeightDestination {
    pub weight: i64,
    pub pod_template_hash: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Condition {
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub reason: String,
    pub message: String,
}

impl Rollout {
    /// The canary steps, if it is a canary Rollout.
    pub fn canary_steps(&self) -> &[Value] {
        self.spec
            .strategy
            .canary
            .as_ref()
            .map(|c| c.steps.as_slice())
            .unwrap_or(&[])
    }

    /// The images of its inline pod template.
    pub fn template_images(&self) -> Vec<String> {
        self.spec
            .template
            .as_ref()
            .map(|t| t.spec.images())
            .unwrap_or_default()
    }

    /// Its `InvalidSpec` condition, when Argo reports the spec invalid
    /// (`status: "True"`). Argo does not run such a Rollout until the spec
    /// changes.
    pub fn invalid_spec(&self) -> Option<&Condition> {
        self.status
            .conditions
            .iter()
            .find(|c| c.kind == INVALID_SPEC_CONDITION && c.status == "True")
    }

    /// Does its status describe the spec as it is now?
    ///
    /// Right after a merge the spec carries the new template while the
    /// status still describes the old one (its phase, its hash, a leftover
    /// abort). A status without an observed generation is not current
    /// (unless the object has no generation either). One that is not a
    /// number is taken as current: the pass still needs the stable
    /// ReplicaSet to run the image ([`crate::gate::judge`]).
    pub fn generation_observed(&self) -> bool {
        match (
            self.status.observed_generation.as_ref(),
            self.status.observed_generation(),
        ) {
            (None, _) => self.metadata.generation == 0,
            (Some(_), Some(observed)) => observed >= self.metadata.generation,
            (Some(_), None) => true,
        }
    }
}

// ---------------------------------------------------------------- AnalysisRun

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AnalysisRun {
    pub metadata: ObjectMeta,
    pub spec: AnalysisRunSpec,
    pub status: AnalysisRunStatus,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AnalysisRunSpec {
    pub metrics: Vec<Metric>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Metric {
    pub name: String,
    pub success_condition: Option<String>,
    pub failure_condition: Option<String>,
    /// An int or a string (IntOrString).
    pub count: Option<Value>,
    pub interval: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AnalysisRunStatus {
    /// `Pending` | `Running` | `Successful` | `Failed` | `Error` |
    /// `Inconclusive`.
    pub phase: String,
    pub message: String,
    pub metric_results: Vec<MetricResult>,
    pub started_at: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MetricResult {
    pub name: String,
    pub phase: String,
    pub message: String,
    pub measurements: Vec<Measurement>,
    pub count: i64,
    pub successful: i64,
    pub failed: i64,
    pub inconclusive: i64,
    pub error: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Measurement {
    pub phase: String,
    /// What the provider returned, as text: `0.997`, `[0.997]`, `[]`.
    pub value: Option<String>,
    pub message: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

// ---------------------------------------------------------------- ReplicaSet

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ReplicaSet {
    pub metadata: ObjectMeta,
    pub spec: ReplicaSetSpec,
    pub status: ReplicaSetStatus,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ReplicaSetSpec {
    pub replicas: Option<i64>,
    pub template: PodTemplate,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReplicaSetStatus {
    pub replicas: i64,
    pub ready_replicas: i64,
    pub available_replicas: i64,
}

impl ReplicaSet {
    /// The pod-template hash Argo labelled it with.
    pub fn pod_template_hash(&self) -> &str {
        self.metadata
            .labels
            .get(POD_TEMPLATE_HASH_LABEL)
            .map(String::as_str)
            .unwrap_or("")
    }
}

// ---------------------------------------------------------------- reads

/// `v` without its `null` object members, at every depth, so a defaulted
/// field reads an explicit `null` as absent.
pub fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, strip_nulls(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

/// Decode an API object, an explicit `null` read as an absent field.
pub fn decode<T: DeserializeOwned>(v: Value) -> Result<T, BrokerError> {
    serde_json::from_value(strip_nulls(v)).map_err(|e| BrokerError::Decode(e.to_string()))
}

async fn get<T: DeserializeOwned>(
    broker: &Broker,
    path: &str,
    query: &[(&str, &str)],
) -> Result<T, BrokerError> {
    decode(broker.kube_get::<Value>(path, query).await?)
}

/// Is `s` a name the Kubernetes API takes as one path segment: a DNS-1123
/// subdomain (namespaces and Rollout names are)? Checked before a path is
/// built from a gate input, so an input can never name another path.
pub fn is_object_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn rollouts_path(namespace: &str) -> String {
    format!(
        "/apis/argoproj.io/v1alpha1/namespaces/{}/rollouts",
        encode_component(namespace)
    )
}

fn analysis_runs_path(namespace: &str) -> String {
    format!(
        "/apis/argoproj.io/v1alpha1/namespaces/{}/analysisruns",
        encode_component(namespace)
    )
}

/// `GET …/namespaces/{ns}/rollouts/{name}`.
pub async fn read_rollout(
    broker: &Broker,
    namespace: &str,
    name: &str,
) -> Result<Rollout, BrokerError> {
    let path = format!("{}/{}", rollouts_path(namespace), encode_component(name));
    get(broker, &path, &[]).await
}

/// A `labelSelector` value matching exactly `labels`.
pub fn label_selector(labels: &BTreeMap<String, String>) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The Rollout's ReplicaSets that it owns: those its selector's
/// `matchLabels` select. A selector of `matchExpressions` only is not
/// translated; then the one ReplicaSet read is the stable one, by the
/// `rollouts-pod-template-hash` label Argo puts on each, which is the one
/// the gate checks. With neither, none.
pub async fn read_replica_sets(
    broker: &Broker,
    rollout: &Rollout,
) -> Result<Vec<ReplicaSet>, BrokerError> {
    let labels = &rollout.spec.selector.match_labels;
    let stable = &rollout.status.stable_rs;
    let selector = if !labels.is_empty() {
        label_selector(labels)
    } else if !stable.is_empty() && stable.bytes().all(|b| b.is_ascii_alphanumeric()) {
        format!("{POD_TEMPLATE_HASH_LABEL}={stable}")
    } else {
        return Ok(Vec::new());
    };
    let path = format!(
        "/apis/apps/v1/namespaces/{}/replicasets",
        encode_component(&rollout.metadata.namespace)
    );
    let list: List<ReplicaSet> = get(broker, &path, &[("labelSelector", &selector)]).await?;
    Ok(list
        .items
        .into_iter()
        .filter(|rs| rs.metadata.owned_by_rollout(&rollout.metadata.name))
        .collect())
}

/// The AnalysisRuns of the Rollout's current pod template: those labelled
/// with its hash and owned by it, plus any its status names that the list
/// missed (each read by name). A failed list is not fatal: the named runs
/// are still read.
pub async fn read_analysis_runs(
    broker: &Broker,
    rollout: &Rollout,
) -> Result<Vec<AnalysisRun>, BrokerError> {
    let namespace = &rollout.metadata.namespace;
    let name = &rollout.metadata.name;
    let mut runs: Vec<AnalysisRun> = Vec::new();
    let hash = &rollout.status.current_pod_hash;
    let mut list_error = None;
    if !hash.is_empty() {
        let selector = format!("{POD_TEMPLATE_HASH_LABEL}={hash}");
        match get::<List<AnalysisRun>>(
            broker,
            &analysis_runs_path(namespace),
            &[("labelSelector", &selector)],
        )
        .await
        {
            Ok(list) => runs.extend(
                list.items
                    .into_iter()
                    .filter(|r| r.metadata.owned_by_rollout(name)),
            ),
            Err(e) => list_error = Some(e),
        }
    }
    let named = named_runs(rollout);
    for run in named {
        if runs.iter().any(|r| r.metadata.name == run) || !is_object_name(&run) {
            continue;
        }
        let path = format!(
            "{}/{}",
            analysis_runs_path(namespace),
            encode_component(&run)
        );
        match get::<AnalysisRun>(broker, &path, &[]).await {
            Ok(r) => runs.push(r),
            Err(e) if e.status() == Some(404) => {}
            Err(e) => return Err(e),
        }
    }
    if runs.is_empty() {
        if let Some(e) = list_error {
            return Err(e);
        }
    }
    runs.sort_by(|a, b| {
        a.metadata
            .creation_timestamp
            .cmp(&b.metadata.creation_timestamp)
            .then_with(|| a.metadata.name.cmp(&b.metadata.name))
    });
    Ok(runs)
}

/// The AnalysisRuns the Rollout's status points at.
pub fn named_runs(rollout: &Rollout) -> Vec<String> {
    let s = &rollout.status;
    [
        &s.canary.current_step_analysis_run_status,
        &s.canary.current_background_analysis_run_status,
        &s.blue_green.pre_promotion_analysis_run_status,
        &s.blue_green.post_promotion_analysis_run_status,
    ]
    .into_iter()
    .flatten()
    .map(|r| r.name.clone())
    .filter(|n| !n.is_empty())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_name_is_one_dns_subdomain() {
        for ok in ["payments", "payments-api", "a.b-c", "x1"] {
            assert!(is_object_name(ok), "{ok}");
        }
        for bad in [
            "", ".", "..", "a/b", "A", "-a", "a-", "a..b", "a b", "a%2Fb",
        ] {
            assert!(!is_object_name(bad), "{bad}");
        }
    }

    #[test]
    fn an_explicit_null_reads_as_an_absent_field() {
        let r: Rollout = decode(serde_json::json!({
            "metadata": { "name": "web", "annotations": null, "labels": null },
            "spec": {
                "workloadRef": { "kind": "Deployment", "name": "web" },
                "template": { "metadata": null, "spec": { "containers": null } },
                "strategy": { "canary": { "steps": null } }
            },
            "status": { "pauseConditions": null, "currentStepIndex": null, "canary": null }
        }))
        .unwrap();
        assert!(r.template_images().is_empty());
        assert!(r.canary_steps().is_empty());
        assert_eq!(r.status.current_step_index, None);
    }

    #[test]
    fn observed_generation_is_read_as_a_string_or_a_number() {
        let r: Rollout = serde_json::from_value(serde_json::json!({
            "metadata": { "generation": 7 },
            "status": { "observedGeneration": "6" }
        }))
        .unwrap();
        assert!(!r.generation_observed());
        let r: Rollout = serde_json::from_value(serde_json::json!({
            "metadata": { "generation": 7 },
            "status": { "observedGeneration": 7 }
        }))
        .unwrap();
        assert!(r.generation_observed());
        let r: Rollout = serde_json::from_value(serde_json::json!({
            "metadata": { "generation": 7 },
            "status": {}
        }))
        .unwrap();
        assert!(!r.generation_observed());
    }
}

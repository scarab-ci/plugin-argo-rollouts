//! `wait-rollout`: the gate this plugin resolves.
//!
//! A Pipeline waits on it with `invoke: plugin:<installation>/wait-rollout`,
//! passing the Rollout (`namespace`, `rollout`) and an image reference
//! (`image`). The plugin asks Scarab for the open waits that name it, reads
//! each Rollout through the broker's read proxy, and answers ([`judge`]):
//!
//! - nothing until the Rollout's pod template carries `image`: right after
//!   the merge, the Rollout still shows the earlier revision, finished and
//!   Healthy;
//! - nothing until the Rollout's status describes that template (its
//!   observed generation), so an earlier update's state is never read as
//!   this one's; except that an `InvalidSpec` condition that has held for
//!   [`INVALID_SPEC_GRACE`] at the same unread generation fails the wait
//!   (Argo may never read a spec it finds invalid; a shorter wait could
//!   fail a good deploy on a condition left from the earlier generation
//!   while the controller is slow);
//! - **fail**, with Argo's message, when Argo aborted the update
//!   (`status.abort`, which a Failed or Error analysis sets) or reports the
//!   spec invalid (an `InvalidSpec` condition);
//! - nothing while the Rollout is Degraded without an abort (a progress
//!   deadline passed): Argo can still recover it, so the note says Degraded
//!   with Argo's message, and the gate's expiry ends a wait that never
//!   recovers;
//! - **pass**, with output `revision` (the `rollout.argoproj.io/revision`
//!   annotation), when the phase is Healthy, the stable ReplicaSet is the
//!   one of the current template (`stableRS == currentPodHash`), and that
//!   ReplicaSet's own pod template carries `image`;
//! - nothing otherwise: the wait stays open, its note says where the
//!   Rollout is (`step 4/8 · 20% · analysis running`), and its expiry ends
//!   it.
//!
//! Before it answers, the plugin builds the view from the same read and
//! keeps it as the wait's provisional snapshot; once the gate API accepts
//! the answer, that snapshot becomes final ([`crate::snapshots`]), so the
//! page shows the Rollout as it was when the gate ended, even after a
//! restart between the answer and the keep. Every fail reason is cut to
//! [`GATE_REASON_MAX_BYTES`], the most the gate API takes.
//!
//! What it knows of Scarab is the gate API's HTTP contract, spelled out here
//! in its own types. It calls that API at the broker's address with its
//! `scarab-api` token, which the kubelet rotates in place: the file is
//! re-read for every request.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::broker::{encode_component, Broker, BrokerError};
use crate::config::{Namespaces, ENV_ALLOWED_NAMESPACES};
use crate::kube::{
    is_object_name, read_analysis_runs, read_replica_sets, read_rollout, ReplicaSet, Rollout,
};
use crate::snapshots::{now_ms, wait_key, Snapshot, Snapshots};
use crate::view::{carries_image, progress_line, rollout_view};

/// The gate's name in `manifest.json`.
pub const WAIT_ROLLOUT: &str = "wait-rollout";
/// The most waits asked for per page.
const PAGE_LIMIT: u32 = 100;
/// How many waits one pass reads at once, so one slow read holds up only
/// its own wait. A pass makes at most four reads per wait it answers and
/// two per wait it leaves open.
pub const GATE_READS_AT_ONCE: usize = 4;
/// The longest body read from the gate API.
const MAX_API_BODY_BYTES: usize = 8 * 1024 * 1024;
/// The most a gate note may hold (the server's bound).
pub const GATE_NOTE_MAX_BYTES: usize = 1024;
/// The most a fail reason may hold (the server refuses a longer one).
pub const GATE_REASON_MAX_BYTES: usize = 1024;
/// How long an `InvalidSpec` condition must hold at a generation Argo has
/// not read before the wait fails ([`judge`]'s `invalid_held`).
pub const INVALID_SPEC_GRACE: Duration = Duration::from_secs(120);
/// The time source of [`GateApi`]: `Instant::now`, or a test's own.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;
/// The most characters of an input a reason repeats.
const MAX_ECHOED_CHARS: usize = 64;

/// One open wait, as `GET /v1/orgs/{org}/gates?pending=true&releaser=me`
/// lists it.
#[derive(Debug, Clone, Deserialize)]
pub struct PendingGate {
    pub run: String,
    pub step: String,
    /// The step's key, which names it in the release URL.
    #[serde(default)]
    pub key: Option<String>,
    pub gate: String,
    pub attempt: String,
    #[serde(default)]
    pub inputs: Value,
}

impl PendingGate {
    /// The snapshot keys of this wait: by step id, and by step key when it
    /// differs (the page's context names the step one way or the other).
    pub fn snapshot_keys(&self) -> Vec<String> {
        let mut keys = vec![wait_key(&self.run, &self.step, &self.attempt)];
        if let Some(k) = self.key.as_deref().filter(|k| *k != self.step) {
            keys.push(wait_key(&self.run, k, &self.attempt));
        }
        keys
    }
}

#[derive(Debug, Deserialize)]
struct Page {
    gates: Vec<PendingGate>,
    #[serde(default)]
    next: Option<String>,
}

/// The `namespace`, `rollout` and `image` inputs of a wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inputs {
    pub namespace: String,
    pub rollout: String,
    pub image: String,
}

/// What the inputs say, or why they name no Rollout this installation may
/// read (`namespaces`). `None`: an input is missing (the wait is not this
/// gate's).
pub fn read_inputs(inputs: &Value, namespaces: &Namespaces) -> Option<Result<Inputs, String>> {
    let namespace = inputs.get("namespace")?.as_str()?.trim();
    let rollout = inputs.get("rollout")?.as_str()?.trim();
    let image = inputs.get("image")?.as_str()?.trim();
    if !is_object_name(namespace) {
        return Some(Err(format!(
            "`namespace` {} is not a Kubernetes namespace name",
            quoted(namespace)
        )));
    }
    if !namespaces.allows(namespace) {
        return Some(Err(format!(
            "`namespace` `{namespace}` is not in this installation's {ENV_ALLOWED_NAMESPACES}"
        )));
    }
    if !is_object_name(rollout) {
        return Some(Err(format!(
            "`rollout` {} is not a Kubernetes object name",
            quoted(rollout)
        )));
    }
    if image.is_empty() {
        return Some(Err("`image` is empty".into()));
    }
    Some(Ok(Inputs {
        namespace: namespace.into(),
        rollout: rollout.into(),
        image: image.into(),
    }))
}

/// `s` quoted for a reason, cut to [`MAX_ECHOED_CHARS`] characters: an
/// input can be any length.
fn quoted(s: &str) -> String {
    match s.char_indices().nth(MAX_ECHOED_CHARS) {
        Some((end, _)) => format!("{:?}…", &s[..end]),
        None => format!("{s:?}"),
    }
}

/// What `wait-rollout` decides about one Rollout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgement {
    /// Stable and Healthy at the image: release with this revision.
    Pass { revision: String },
    /// Argo aborted the update or reports its spec invalid: fail with this.
    Fail { reason: String },
    /// Not yet; why.
    Wait { why: String },
}

/// Does deciding on `r` need its ReplicaSets? Only when everything the
/// Rollout says points to a pass: the template carries `image`, the status
/// is current, nothing aborted, the phase Healthy and the stable hash the
/// current one.
pub fn needs_replica_sets(r: &Rollout, image: &str) -> bool {
    let s = &r.status;
    carries_image(&r.template_images(), image)
        && r.generation_observed()
        && !s.abort
        && s.phase == "Healthy"
        && !s.current_pod_hash.is_empty()
        && s.stable_rs == s.current_pod_hash
}

/// Why the wait fails when Argo reports `r`'s spec invalid (its
/// `InvalidSpec` condition, else the status message), or `None`.
fn invalid_spec_reason(r: &Rollout, name: &str) -> Option<String> {
    let c = r.invalid_spec()?;
    let detail = match c.message.trim() {
        "" => r.status.message.trim(),
        m => m,
    };
    let head = format!("Rollout `{name}` has an invalid spec");
    Some(if detail.is_empty() {
        head
    } else {
        format!("{head}: {detail}")
    })
}

/// Does `r` report its spec invalid at a generation Argo has not read?
/// The generation, when it does. [`resolve_pass`] keeps when each wait
/// first saw it, for [`judge`]'s `invalid_held`.
pub fn invalid_unread(r: &Rollout) -> Option<i64> {
    (!r.generation_observed() && r.invalid_spec().is_some()).then_some(r.metadata.generation)
}

/// `wait-rollout` on one Rollout. A pure function of what the API said, so
/// every rule is a table test. `replica_sets` is read only when
/// [`needs_replica_sets`] says so; pass `&[]` otherwise.
/// `invalid_held`: the same [`invalid_unread`] generation has been seen
/// for at least [`INVALID_SPEC_GRACE`].
pub fn judge(
    r: &Rollout,
    replica_sets: &[ReplicaSet],
    image: &str,
    invalid_held: bool,
) -> Judgement {
    let name = format!("{}/{}", r.metadata.namespace, r.metadata.name);
    let s = &r.status;
    // Never valid without a change to the Rollout itself: fail now rather
    // than at the gate's expiry. A workloadRef Rollout may still carry an
    // empty `template`, so the reference is checked first.
    if r.spec.workload_ref.is_some() {
        return Judgement::Fail {
            reason: format!(
                "Rollout `{name}` takes its pod template from a workloadRef; \
                 wait-rollout reads only a Rollout's own template"
            ),
        };
    }
    if r.spec.template.is_none() {
        return Judgement::Fail {
            reason: format!("Rollout `{name}` has no pod template"),
        };
    }
    let template = r.template_images();
    if !carries_image(&template, image) {
        let shown: Vec<String> = template.iter().take(3).map(|i| format!("`{i}`")).collect();
        let more = if template.len() > 3 { ", …" } else { "" };
        return Judgement::Wait {
            why: format!(
                "waiting for Rollout `{name}` to carry `{image}`; its pod template has {}{more}{}",
                if shown.is_empty() {
                    "no images".to_string()
                } else {
                    shown.join(", ")
                },
                r.metadata
                    .revision()
                    .map(|rev| format!(" (revision {rev})"))
                    .unwrap_or_default()
            ),
        };
    }
    if !r.generation_observed() {
        // Argo may never read a spec it finds invalid, so the wait would
        // last until its expiry. It fails only once the condition has held
        // for INVALID_SPEC_GRACE: until Argo reads the new generation, the
        // condition can be left from the earlier one.
        if let Some(reason) = invalid_spec_reason(r, &name) {
            if invalid_held {
                return Judgement::Fail { reason };
            }
            return Judgement::Wait {
                why: format!(
                    "waiting for Argo Rollouts to read the new pod template of `{name}`; \
                     it reports the spec invalid"
                ),
            };
        }
        return Judgement::Wait {
            why: format!("waiting for Argo Rollouts to read the new pod template of `{name}`"),
        };
    }
    let message = s.message.trim();
    let with_message = |head: String| {
        if message.is_empty() {
            head
        } else {
            format!("{head}: {message}")
        }
    };
    // A Failed or Error AnalysisRun makes Argo set `abort` in the same
    // status update, so `abort` is the one sign of a failed analysis. The
    // AnalysisRun's status alone is not read: after a retry it can still
    // say Failed while Argo runs the update again.
    if s.abort {
        return Judgement::Fail {
            reason: with_message(format!("Rollout `{name}` was aborted")),
        };
    }
    if let Some(reason) = invalid_spec_reason(r, &name) {
        return Judgement::Fail { reason };
    }
    // Degraded without an abort: a progress deadline passed. Argo can still
    // recover the Rollout, so the gate waits; its expiry ends the wait.
    if s.phase == "Degraded" {
        return Judgement::Wait {
            why: with_message(format!(
                "waiting for Rollout `{name}` to recover from Degraded"
            )),
        };
    }
    if !needs_replica_sets(r, image) {
        return Judgement::Wait {
            why: progress_line(r),
        };
    }
    let stable = replica_sets
        .iter()
        .find(|rs| rs.pod_template_hash() == s.stable_rs);
    let Some(stable) = stable else {
        return Judgement::Wait {
            why: format!(
                "Healthy, but the stable ReplicaSet `{}` of `{name}` was not found",
                s.stable_rs
            ),
        };
    };
    if !carries_image(&stable.spec.template.spec.images(), image) {
        return Judgement::Wait {
            why: format!(
                "Healthy, but the stable ReplicaSet of `{name}` does not run `{image}` yet"
            ),
        };
    }
    match r.metadata.revision() {
        Some(revision) => Judgement::Pass {
            revision: revision.to_string(),
        },
        None => Judgement::Wait {
            why: format!("Healthy, but `{name}` has no revision annotation yet"),
        },
    }
}

/// A client of the gate API, at the broker's address.
#[derive(Clone)]
pub struct GateApi {
    http: reqwest::Client,
    base: String,
    token_file: PathBuf,
    request_timeout: Duration,
    /// The namespaces whose Rollouts it answers waits on; a wait naming
    /// another fails.
    namespaces: Namespaces,
    /// The note last posted on each open wait, so a note is posted when it
    /// changes, not every pass.
    noted: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Each open wait whose Rollout reports its spec invalid at a
    /// generation Argo has not read ([`invalid_unread`]): that generation,
    /// and when a pass first saw it so.
    invalid_unread:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, (i64, Instant)>>>,
    clock: Clock,
}

impl GateApi {
    pub fn new(
        base_url: &str,
        token_file: PathBuf,
        request_timeout: Duration,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!(
                "scarab-plugin-argo-rollouts/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Self {
            http,
            base: base_url.trim_end_matches('/').to_string(),
            token_file,
            request_timeout,
            namespaces: Namespaces::any(),
            noted: Default::default(),
            invalid_unread: Default::default(),
            clock: Arc::new(Instant::now),
        })
    }

    /// Read the time from `clock` (a test's own) instead of
    /// `Instant::now`.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Answer waits only on Rollouts in `namespaces`; a wait naming another
    /// fails with that reason, before any read.
    pub fn with_namespaces(mut self, namespaces: Namespaces) -> Self {
        self.namespaces = namespaces;
        self
    }

    fn note_key(gate: &PendingGate) -> String {
        wait_key(&gate.run, &gate.step, &gate.attempt)
    }

    fn step_url(&self, gate: &PendingGate, what: &str) -> String {
        format!(
            "{}/v1/runs/{}/gates/{}/{what}",
            self.base,
            encode_component(&gate.run),
            encode_component(gate.key.as_deref().unwrap_or(&gate.step))
        )
    }

    /// Post `why` as the note on `gate`'s open wait, unless it is the note
    /// already posted there. A server without the note route (404) is not
    /// asked again until the note changes; any other failure is tried again
    /// next pass.
    pub async fn note_if_changed(&self, gate: &PendingGate, why: &str) -> Result<(), BrokerError> {
        let key = Self::note_key(gate);
        let note = truncate(why.trim(), GATE_NOTE_MAX_BYTES);
        if note.is_empty() {
            return Ok(());
        }
        {
            let mut noted = self.noted.lock().unwrap_or_else(|p| p.into_inner());
            if noted.get(&key).map(String::as_str) == Some(note) {
                return Ok(());
            }
            noted.insert(key.clone(), note.to_string());
        }
        let body = json!({ "attempt": gate.attempt, "note": note });
        let sent = self
            .send(
                self.http
                    .post(self.step_url(gate, "note"))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.to_string()),
            )
            .await;
        if let Err(e) = &sent {
            if e.status() != Some(404) {
                self.noted
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&key);
            }
        }
        sent.map(|_| ())
    }

    /// Note this pass's [`invalid_unread`] generation of `gate`'s Rollout
    /// (or forget it, `None`), and say whether that generation has been
    /// seen so for at least [`INVALID_SPEC_GRACE`]. A new generation
    /// starts the time again.
    fn invalid_held(&self, gate: &PendingGate, generation: Option<i64>) -> bool {
        let key = Self::note_key(gate);
        let now = (self.clock)();
        let mut seen = self
            .invalid_unread
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(g) = generation else {
            seen.remove(&key);
            return false;
        };
        let kept = seen.get(&key).copied();
        let since = match kept {
            Some((kept, since)) if kept == g => since,
            _ => {
                seen.insert(key, (g, now));
                now
            }
        };
        now.saturating_duration_since(since) >= INVALID_SPEC_GRACE
    }

    /// Forget the notes, and the invalid specs seen, of waits that are no
    /// longer open.
    fn forget_closed_waits(&self, gates: &[PendingGate]) {
        let open: std::collections::HashSet<String> = gates.iter().map(Self::note_key).collect();
        self.noted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|k, _| open.contains(k));
        self.invalid_unread
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|k, _| open.contains(k));
    }

    fn token(&self) -> Result<String, BrokerError> {
        let raw = std::fs::read_to_string(&self.token_file)
            .map_err(|e| BrokerError::Token(format!("{}: {e}", self.token_file.display())))?;
        let token = raw.trim().to_string();
        if token.is_empty() {
            return Err(BrokerError::Token(format!(
                "{} is empty",
                self.token_file.display()
            )));
        }
        Ok(token)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Vec<u8>, BrokerError> {
        let resp = req
            .bearer_auth(self.token()?)
            .timeout(self.request_timeout)
            .send()
            .await
            .map_err(|e| BrokerError::Transport(e.to_string()))?;
        let status = resp.status();
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_API_BODY_BYTES as u64)
        {
            return Err(BrokerError::Decode("response body too large".into()));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| BrokerError::Transport(e.to_string()))?;
        if bytes.len() > MAX_API_BODY_BYTES {
            return Err(BrokerError::Decode("response body too large".into()));
        }
        if !status.is_success() {
            return Err(BrokerError::Status {
                status: status.as_u16(),
                retry_after: None,
                body: String::from_utf8_lossy(&bytes[..bytes.len().min(64 * 1024)]).into_owned(),
            });
        }
        Ok(bytes.to_vec())
    }

    /// Every open wait naming this plugin in `org`, all pages.
    pub async fn pending(&self, org: &str) -> Result<Vec<PendingGate>, BrokerError> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut url = format!(
                "{}/v1/orgs/{}/gates?pending=true&releaser=me&limit={PAGE_LIMIT}",
                self.base,
                encode_component(org)
            );
            if let Some(a) = &after {
                url.push_str(&format!("&after={}", encode_component(a)));
            }
            let bytes = self.send(self.http.get(url)).await?;
            let page: Page =
                serde_json::from_slice(&bytes).map_err(|e| BrokerError::Decode(e.to_string()))?;
            out.extend(page.gates);
            match page.next {
                Some(n) => after = Some(n),
                None => return Ok(out),
            }
        }
    }

    /// Answer `gate`'s wait: release with `revision`, or fail with `reason`.
    pub async fn answer(&self, gate: &PendingGate, verdict: &Judgement) -> Result<(), BrokerError> {
        let body = match verdict {
            Judgement::Pass { revision } => json!({
                "attempt": gate.attempt,
                "passed": true,
                "outputs": { "revision": revision },
            }),
            Judgement::Fail { reason } => json!({
                "attempt": gate.attempt,
                "passed": false,
                "reason": truncate(reason.trim(), GATE_REASON_MAX_BYTES),
            }),
            Judgement::Wait { .. } => return Ok(()),
        };
        self.send(
            self.http
                .post(self.step_url(gate, "release"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
        )
        .await
        .map(|_| ())
    }
}

/// At most `max` bytes of `s`, cut at a character boundary.
fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// What one pass did with each wait.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PassReport {
    pub released: Vec<String>,
    pub failed: Vec<String>,
    pub waiting: Vec<String>,
    /// Why each wait in `waiting` is not answered yet, by the same key.
    pub waiting_why: std::collections::BTreeMap<String, String>,
    /// Waits not answered this pass: an input missing, the API unreadable,
    /// or the answer refused. Logged and tried again next pass.
    pub errors: Vec<String>,
}

enum Outcome {
    /// Not a `wait-rollout` wait: left alone.
    Skipped,
    Released,
    Failed,
    Waiting(String),
    Error(String),
}

/// One pass: answer every open `wait-rollout` wait in `org` that the
/// Rollout has decided. A wait for a gate this plugin does not know is left
/// alone. Up to [`GATE_READS_AT_ONCE`] waits are read at once; the report
/// lists them in the order the gate API listed them.
pub async fn resolve_pass(
    broker: &Broker,
    api: &GateApi,
    snapshots: &Snapshots,
    org: &str,
) -> Result<PassReport, BrokerError> {
    let gates = api.pending(org).await?;
    // By index: a closure over `&PendingGate` makes the future fail `Send`
    // under `tokio::spawn` (rustc's higher-ranked lifetime limit).
    let mut outcomes: Vec<(usize, Outcome)> = stream::iter(0..gates.len())
        .map(|i| {
            let gate = &gates[i];
            async move { (i, resolve_one(broker, api, snapshots, gate).await) }
        })
        .buffer_unordered(GATE_READS_AT_ONCE)
        .collect()
        .await;
    outcomes.sort_by_key(|(i, _)| *i);
    api.forget_closed_waits(&gates);
    let mut report = PassReport::default();
    for (i, outcome) in outcomes {
        let gate = &gates[i];
        let key = format!("{}/{}", gate.run, gate.step);
        match outcome {
            Outcome::Skipped => {}
            Outcome::Released => report.released.push(key),
            Outcome::Failed => report.failed.push(key),
            Outcome::Waiting(why) => {
                report.waiting_why.insert(key.clone(), why);
                report.waiting.push(key);
            }
            Outcome::Error(e) => report.errors.push(format!("{key}: {e}")),
        }
    }
    Ok(report)
}

async fn resolve_one(
    broker: &Broker,
    api: &GateApi,
    snapshots: &Snapshots,
    gate: &PendingGate,
) -> Outcome {
    if gate.gate != WAIT_ROLLOUT {
        return Outcome::Skipped;
    }
    let inputs = match read_inputs(&gate.inputs, &api.namespaces) {
        None => return Outcome::Error("no `namespace`, `rollout` or `image` input".into()),
        Some(Ok(inputs)) => inputs,
        Some(Err(reason)) => {
            // Never valid later: fail now.
            let verdict = Judgement::Fail { reason };
            return match api.answer(gate, &verdict).await {
                Ok(()) => Outcome::Failed,
                Err(e) => Outcome::Error(format!("answering: {e}")),
            };
        }
    };
    let name = format!("{}/{}", inputs.namespace, inputs.rollout);
    let rollout = match read_rollout(broker, &inputs.namespace, &inputs.rollout).await {
        Ok(r) => r,
        Err(e) => return Outcome::Error(format!("reading Rollout `{name}`: {e}")),
    };
    let mut replica_sets: Option<Vec<ReplicaSet>> = None;
    if needs_replica_sets(&rollout, &inputs.image) {
        match read_replica_sets(broker, &rollout).await {
            Ok(rs) => replica_sets = Some(rs),
            Err(e) => return Outcome::Error(format!("reading ReplicaSets of `{name}`: {e}")),
        }
    }
    let invalid_held = api.invalid_held(gate, invalid_unread(&rollout));
    let verdict = judge(
        &rollout,
        replica_sets.as_deref().unwrap_or(&[]),
        &inputs.image,
        invalid_held,
    );
    if let Judgement::Wait { why } = verdict {
        // A status line for the Run page: a note that cannot be posted
        // never holds the wait up.
        if let Err(e) = api.note_if_changed(gate, &why).await {
            tracing::debug!(error = %e, status = ?e.status(), "rollouts: gate note not posted");
        }
        return Outcome::Waiting(why);
    }
    let snapshot = decided_snapshot(broker, &rollout, replica_sets, &inputs, &verdict).await;
    // Kept, on disk when there is one, before the answer is sent: a restart
    // right after the gate API accepts it still has the view that decided
    // it.
    let provisional = snapshots
        .put_provisional(&gate.snapshot_keys(), snapshot)
        .await;
    if let Err(e) = api.answer(gate, &verdict).await {
        // Refused (or never sent): the wait stays open, the page goes on
        // reading the Rollout live, and the wait gets back what it held.
        // With no answer at all (the connection failed), the gate API may
        // have taken it: the provisional snapshot stays, and the next pass
        // replaces it if the wait is still open.
        if !matches!(e, BrokerError::Transport(_)) {
            snapshots.discard(provisional).await;
        }
        return Outcome::Error(format!("answering: {e}"));
    }
    snapshots.promote(provisional).await;
    match verdict {
        Judgement::Pass { .. } => Outcome::Released,
        _ => Outcome::Failed,
    }
}

/// The snapshot of the read that decided `verdict`, built before the
/// answer is sent. The Rollout is the one judged; the AnalysisRuns and
/// ReplicaSets are read now (a read that fails leaves them out, and never
/// holds the answer up).
async fn decided_snapshot(
    broker: &Broker,
    rollout: &Rollout,
    replica_sets: Option<Vec<ReplicaSet>>,
    inputs: &Inputs,
    verdict: &Judgement,
) -> Snapshot {
    let replica_sets = match replica_sets {
        Some(rs) => rs,
        None => read_replica_sets(broker, rollout)
            .await
            .unwrap_or_else(|e| {
                tracing::debug!(error = %e, "rollouts: snapshot without ReplicaSets");
                Vec::new()
            }),
    };
    let analysis_runs = read_analysis_runs(broker, rollout)
        .await
        .unwrap_or_else(|e| {
            tracing::debug!(error = %e, "rollouts: snapshot without AnalysisRuns");
            Vec::new()
        });
    let view = rollout_view(rollout, &inputs.image, &analysis_runs, &replica_sets);
    let outcome = match verdict {
        Judgement::Pass { .. } => "passed",
        _ => "failed",
    };
    Snapshot {
        taken_at: now_ms(),
        is_final: false,
        provisional: true,
        outcome: Some(outcome.into()),
        view,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_ends_on_a_character_boundary() {
        assert_eq!(truncate("abc", 10), "abc");
        assert_eq!(truncate("abc", 2), "ab");
        // `é` is two bytes: a cut inside it drops it whole.
        assert_eq!(truncate("aé", 2), "a");
        let long = "é".repeat(1000);
        let cut = truncate(&long, GATE_REASON_MAX_BYTES);
        assert!(cut.len() <= GATE_REASON_MAX_BYTES);
        assert_eq!(cut.len(), GATE_REASON_MAX_BYTES);
    }

    #[test]
    fn an_echoed_input_is_cut() {
        assert_eq!(quoted(".."), "\"..\"");
        let q = quoted(&"x".repeat(10_000));
        assert!(q.len() < 80, "{q}");
        assert!(q.ends_with('…'));
    }
}

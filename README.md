# plugin-argo-rollouts

The Argo Rollouts plugin for [Scarab](https://github.com/thulasi-ram/scarab-ci).
It provides one gate, `wait-rollout`, and a page Scarab shows below that
gate's step on the Run page.

A Step that invokes `plugin:<installation>/wait-rollout` waits until the
Rollout runs the given image as its stable revision and Argo Rollouts reports
it Healthy, and then passes that revision number to the Steps after it. It
fails when Argo Rollouts aborts the update or reports the Rollout Degraded,
with Argo's message as the reason.

```yaml
- id: canary
  needs: [bump]
  invoke: plugin:rollouts-prod/wait-rollout
  with:
    namespace: payments
    rollout: payments-api
    image: ${{ outputs.bump.image }}
  gate_expires_after: 7200

- id: smoke
  image: cgr.dev/chainguard/busybox@sha256:…
  needs: [canary]
  env: [[REVISION, "${{ outputs.canary.revision }}"]]
```

## What the gate checks

On each pass (every 15 s) the plugin reads the Rollout and decides:

1. **Wait** until the Rollout's pod template carries `image`. Right after the
   merge, the Rollout still shows the earlier revision, finished and Healthy.
2. **Wait** until the Rollout's status describes that template
   (`status.observedGeneration` equals `metadata.generation`), so an earlier
   update's state is not read as this one's.
3. **Fail** when `status.abort` is true or `status.phase` is `Degraded`.
4. **Pass** when `status.phase` is `Healthy`, the stable ReplicaSet is the
   current template's (`status.stableRS` equals `status.currentPodHash`), and
   that ReplicaSet's own pod template carries `image`. The output `revision`
   is the Rollout's `rollout.argoproj.io/revision` annotation.

While it waits, the gate note on the Run page says where the Rollout is, for
example `step 4/8 · 20% · analysis running` or
`blue-green · active 5d7f9c8b6f · preview 7c9e1a5b4d · paused until promoted`.

Images are compared as references: `nginx` and `docker.io/library/nginx:latest`
are the same image. A tag is not resolved to a digest.

A Rollout that takes its pod template from a Deployment (`workloadRef`) fails
the gate: the plugin reads only a Rollout's own template.

## The page

Below the gate's step, Scarab shows the plugin's page in a sandboxed frame:

- the traffic split between the new revision and the stable one, with a tick
  at each of the Rollout's own `setWeight` steps and a mark at each pause and
  analysis step;
- each analysis metric's measurements as a line against its threshold, when
  the metric's `successCondition` (or `failureCondition`) is a comparison of
  `result` with a number;
- the revisions and the images each runs;
- for a blue-green Rollout, the active and preview revisions.

The page is read-only: it does not promote or abort. While the gate is open
it reads the Rollout every 5 s. Once the gate has ended, it shows the
Rollout as the plugin read it when the gate ended, not as it is now. The
plugin keeps those snapshots in memory, and on disk when the installation
mounts a volume at `/data`; without a volume, a restart loses them and the
page says so.

Without traffic routing, Argo Rollouts makes the split by Pod counts; the
page then shows the step's `setWeight` and says so.

## Screenshots

| State | Light | Dark |
|---|---|---|
| Progressing: step 4 of 8, 20%, analysis running | ![progressing, light](docs/screenshots/progressing-light.png) | ![progressing, dark](docs/screenshots/progressing-dark.png) |
| Paused until promoted | ![paused, light](docs/screenshots/paused-light.png) | ![paused, dark](docs/screenshots/paused-dark.png) |
| Aborted by a failed analysis (gate failed) | ![aborted, light](docs/screenshots/aborted-light.png) | ![aborted, dark](docs/screenshots/aborted-dark.png) |
| Healthy at the new revision (gate passed) | ![healthy, light](docs/screenshots/healthy-light.png) | ![healthy, dark](docs/screenshots/healthy-dark.png) |
| Waiting for the merge to reach the Rollout | ![waiting, light](docs/screenshots/waiting-light.png) | ![waiting, dark](docs/screenshots/waiting-dark.png) |
| Blue-green, paused before promotion | ![blue-green, light](docs/screenshots/blue-green-light.png) | ![blue-green, dark](docs/screenshots/blue-green-dark.png) |

To see the page without a cluster:

```sh
cargo run --example preview        # then open http://127.0.0.1:8090/
```

`examples/preview.rs` serves `preview/index.html`, a parent page that mounts
the frame as Scarab's Run page does (`<iframe sandbox="allow-scripts">`, the
`scarab-frame/1` bridge, the Mono palette's theme tokens), and answers
`api/data` with the plugin's own view of the fixtures in
`tests/fixtures/kube/`, under the Content-Security-Policy Scarab sets on a
frame. The URL picks the state, theme and width:
`http://127.0.0.1:8090/?state=aborted&theme=dark&width=phone`. A port other
than 8090 goes after the command: `cargo run --example preview -- 9000`.

## What it reads

Everything goes through Scarab's broker, which holds the cluster token and
allows only the `GET` requests `manifest.json` lists for the `kubernetes`
connection:

| Request | Why |
|---|---|
| `GET /version` | the reachability check, every minute |
| `GET /apis/argoproj.io/v1alpha1/namespaces/*/rollouts/*` | the Rollout |
| `GET /apis/argoproj.io/v1alpha1/namespaces/*/analysisruns?labelSelector=…` | the current revision's AnalysisRuns, by `rollouts-pod-template-hash` |
| `GET /apis/argoproj.io/v1alpha1/namespaces/*/analysisruns/*` | an AnalysisRun the Rollout's status names |
| `GET /apis/apps/v1/namespaces/*/replicasets?labelSelector=…` | the Rollout's ReplicaSets, by its selector |

It never writes to the cluster.

## Install

An org admin installs it like any other plugin:

1. Fetch the manifest at a full commit of this repository:
   `github.com/scarab-ci/plugin-argo-rollouts//manifest.json@<commit>`.
2. Install the image built from the same commit, pinned by digest. Each push
   to `main` publishes `ghcr.io/scarab-ci/plugin-argo-rollouts` for
   linux/amd64 and linux/arm64, tagged `sha-<commit>` and `edge`.
3. Bind the `kubernetes` connection slot to the target cluster's API server
   URL with a bearer token of the ServiceAccount below, and the cluster's CA
   certificate.
4. Optionally set `ROLLOUTS_DASHBOARD_URL` to your Argo Rollouts dashboard
   (`https://rollouts.example.com`). The page then links each Rollout at
   `<url>/rollouts/rollout/<namespace>/<name>`. Scarab opens a link only to
   the origin of one of the installation's connections, so the link opens
   only when the dashboard is served from the API server's origin.
5. Optionally give the installation a volume (mounted at `/data`) to keep
   snapshots across restarts.

### The ServiceAccount on the target cluster

The token needs to read Rollouts, AnalysisRuns and ReplicaSets, nothing
else. For every namespace:

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: scarab-rollouts-reader
  namespace: scarab
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: scarab-rollouts-reader
rules:
  - apiGroups: ["argoproj.io"]
    resources: ["rollouts", "analysisruns"]
    verbs: ["get", "list", "watch"]
  - apiGroups: ["apps"]
    resources: ["replicasets"]
    verbs: ["get", "list", "watch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: scarab-rollouts-reader
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: scarab-rollouts-reader
subjects:
  - kind: ServiceAccount
    name: scarab-rollouts-reader
    namespace: scarab
```

To limit it to some namespaces, bind the ClusterRole with a RoleBinding in
each of them instead of the ClusterRoleBinding. `GET /version` needs no
rule: every authenticated client may read it.

A token for the connection, from a Secret Kubernetes keeps filled:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: scarab-rollouts-reader
  namespace: scarab
  annotations:
    kubernetes.io/service-account.name: scarab-rollouts-reader
type: kubernetes.io/service-account-token
```

```sh
kubectl -n scarab get secret scarab-rollouts-reader -o jsonpath='{.data.token}' | base64 -d
```

`kubectl create token` works too, but the API server may cap the duration
it is asked for, and the connection stops working when the token expires.

## Develop

```sh
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
node --check ui/app.js
docker build -t plugin-argo-rollouts .
```

The tests run the plugin against a fake broker and a fake Kubernetes API,
both in process: no cluster and no network calls. The `scarab-plugin`
dev-dependency (the manifest types and the read-rule matcher Scarab's broker
uses) is a path to a Scarab checkout until a Scarab release has the
manifest's `ui` field; then it is pinned to that release's tag, and the
Docker and CI builds, which cannot reach the path, work.

`tests/fixtures/broker_routes.json` lists the broker routes this plugin
calls, and `tests/broker_routes.rs` checks it calls no others and that every
read is one of `manifest.json`'s read rules.

The page (`ui/`) is plain HTML, CSS and JavaScript with no build step. It
runs in a sandboxed frame with an opaque origin under a CSP that allows
script, style and requests only from its own base: no inline scripts, no
other sites, no storage. Its colours and fonts are Scarab's theme tokens,
which the parent sends in `scarab:context`. The static files are readable
by anyone who knows the installation id, so they hold no secrets; the data
comes from `/ui/api/data`, which Scarab calls with the viewer's frame token
and the frame context header.

## License

AGPL-3.0-only, as Scarab.

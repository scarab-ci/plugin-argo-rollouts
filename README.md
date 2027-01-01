# plugin-argo-rollouts

The Argo Rollouts plugin for [Scarab](https://github.com/thulasi-ram/scarab-ci).
It provides one gate, `wait-rollout`, and a page Scarab shows below that
gate's step on the Run page.

A Step that invokes `plugin:<installation>/wait-rollout` waits until the
Rollout runs the given image as its stable revision and Argo Rollouts reports
it Healthy, and then passes that revision number to the Steps after it. It
fails when Argo Rollouts aborts the update or reports the spec invalid, with
Argo's message as the reason. A Degraded Rollout keeps the gate waiting until
it recovers or the gate expires.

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
   update's state is not read as this one's. One exception: an
   `InvalidSpec` condition that has held for 2 minutes at the same unread
   generation fails the gate, since Argo may never read a spec it finds
   invalid. Until then the gate note says Argo reports the spec invalid:
   the condition can be left from the earlier generation while the
   controller has not caught up. A new generation starts the 2 minutes
   again.
3. **Fail** when `status.abort` is true. Argo sets it when an analysis ends
   Failed or Error, and when someone aborts the update.
4. **Fail** when the Rollout has an `InvalidSpec` condition with status
   `True`: Argo does not run that spec until it changes.
5. **Wait** while `status.phase` is `Degraded` without an abort, for example
   after `ProgressDeadlineExceeded`. Argo can recover the Rollout from this,
   so the gate note says `Degraded` with Argo's message, and the gate's
   `gate_expires_after` ends a wait that never recovers.
6. **Pass** when `status.phase` is `Healthy`, the stable ReplicaSet is the
   current template's (`status.stableRS` equals `status.currentPodHash`), and
   that ReplicaSet's own pod template carries `image`. The output `revision`
   is the Rollout's `rollout.argoproj.io/revision` annotation.

While it waits, the gate note on the Run page says where the Rollout is, for
example `step 4/8 · 20% · analysis running` or
`blue-green · active 5d7f9c8b6f · preview 7c9e1a5b4d · paused until promoted`.

Every fail reason is cut to 1024 bytes, the most Scarab takes.

Images are compared as references: `nginx` and `docker.io/library/nginx:latest`
are the same image. A tag is not resolved to a digest.

Pass `image` as a tag used for one build only (a commit SHA) or as a digest.
With a tag that moves, such as `latest` or `main`, the Rollout may already
carry that reference from an earlier deploy, finished and Healthy, and the
gate passes on that earlier revision. The plugin cannot tell this case from a
Run that waits again on an image that is already deployed, which should pass,
so it does not try.

A Rollout whose selector has only `matchExpressions` is read through its
stable ReplicaSet alone (found by the `rollouts-pod-template-hash` label), so
the page lists only that revision.

A Rollout that takes its pod template from a Deployment (`workloadRef`) fails
the gate: the plugin reads only a Rollout's own template.

## Who can read what

Anyone who can write a Pipeline that invokes the gate can name any namespace
and Rollout. The plugin then reads that Rollout, its AnalysisRuns and its
ReplicaSets, and the Run page shows them to anyone who can read the Run: pod
template images, analysis results and Argo's messages. Two settings limit it:

- the cluster token's RBAC, which the API server enforces. Bind it only in
  the namespaces Pipelines should deploy to (the default below);
- `ALLOWED_NAMESPACES`, which the plugin enforces. A wait naming another
  namespace fails with a reason saying so, and the page answers the same
  reason, both before any read.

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
Rollout as the plugin read it when the gate ended, not as it is now. When
the plugin answers the gate, it keeps the read that decided the answer
before it sends the answer. The plugin keeps those snapshots in memory (at
most 2048 of them and 64 MiB), and on disk when the installation mounts a
volume at `/data`; without a volume, a restart loses them and the page says
so.

Without traffic routing, Argo Rollouts makes the split by Pod counts; the
page then shows the step's `setWeight` and says so.

## Screenshots

| State | Light | Dark |
|---|---|---|
| Progressing: step 4 of 8, 20%, analysis running | ![progressing, light](docs/screenshots/progressing-light.png) | ![progressing, dark](docs/screenshots/progressing-dark.png) |
| Paused until promoted | ![paused, light](docs/screenshots/paused-light.png) | ![paused, dark](docs/screenshots/paused-dark.png) |
| Degraded past its progress deadline (the gate still waits) | ![degraded, light](docs/screenshots/degraded-light.png) | ![degraded, dark](docs/screenshots/degraded-dark.png) |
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
`http://127.0.0.1:8090/?state=aborted&theme=dark&width=phone`. The states
are `waiting`, `progressing`, `paused`, `blue-green` and `degraded` (gate
open), `aborted` (failed), `healthy` (passed), `expired` and `cancelled`. A port other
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
4. Optionally set `ALLOWED_NAMESPACES` to a comma-separated list of
   namespaces (`payments,checkout`). Unset, the plugin reads in any
   namespace the token can read. A value that names no namespace (`,`, or
   the key set to an empty value) stops the plugin at start.
5. Optionally, on the plugin's page in Scarab, set the URL of the
   `dashboard` link to your Argo Rollouts dashboard
   (`https://rollouts.example.com`). The step page shows an "Open in Argo
   Rollouts" button only when it is set, and the button asks Scarab to open
   `<url>/rollouts/rollout/<namespace>/<name>`. It takes the namespace and
   name from its read of the Rollout, so with no read to show (for example
   an ended gate with no kept view) there is no button; nor is there when
   the namespace or name is `.` or `..`. The plugin never sees the address.
6. Optionally give the installation a volume (mounted at `/data`) to keep
   snapshots across restarts.

### The ServiceAccount on the target cluster

The token needs three reads: `get` on Rollouts, `get` and `list` on
AnalysisRuns, and `list` on ReplicaSets. Bind them in each namespace the
Pipelines deploy to, with a Role and a RoleBinding per namespace (here
`payments`):

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: scarab-rollouts-reader
  namespace: scarab
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: scarab-rollouts-reader
  namespace: payments
rules:
  - apiGroups: ["argoproj.io"]
    resources: ["rollouts"]
    verbs: ["get"]
  - apiGroups: ["argoproj.io"]
    resources: ["analysisruns"]
    verbs: ["get", "list"]
  - apiGroups: ["apps"]
    resources: ["replicasets"]
    verbs: ["list"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: scarab-rollouts-reader
  namespace: payments
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: scarab-rollouts-reader
subjects:
  - kind: ServiceAccount
    name: scarab-rollouts-reader
    namespace: scarab
```

With many namespaces, write the rules once as a ClusterRole and bind it with
a RoleBinding in each namespace. A ClusterRoleBinding gives the token every
namespace, and with it every Pipeline author (see "Who can read what").
`GET /version` needs no rule: every authenticated client may read it.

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

## Verify a release

The image of a release is signed with
[cosign](https://docs.sigstore.dev/cosign/), and has a build provenance (which
workflow built it, from which commit) and an SBOM for each platform. They help
you check that what you install is what this repository built. They do not say
that it has no bugs.

Releases up to `v0.1.1` have none of this, and the commands below fail on them.

There is no public key to fetch. The signature's certificate names the workflow
file and the tag it ran for, and GitHub vouches for both:

| | |
|---|---|
| Identity | `https://github.com/scarab-ci/plugin-argo-rollouts/.github/workflows/image.yml@refs/tags/v<version>` |
| Issuer | `https://token.actions.githubusercontent.com` |

Use cosign 3.1.7 or later:

```sh
VERSION=X.Y.Z
DIGEST=$(docker buildx imagetools inspect "ghcr.io/scarab-ci/plugin-argo-rollouts:$VERSION" --format '{{.Manifest.Digest}}')

cosign verify "ghcr.io/scarab-ci/plugin-argo-rollouts@$DIGEST" \
  --certificate-identity "https://github.com/scarab-ci/plugin-argo-rollouts/.github/workflows/image.yml@refs/tags/v$VERSION" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

Add `--certificate-github-workflow-sha <commit>`, with the commit you install
`manifest.json` at, to check that the image was built from the same one. Then
install the image by the digest you checked.

The provenance and the SBOMs need the [GitHub CLI](https://cli.github.com/),
signed in:

```sh
gh attestation verify "oci://ghcr.io/scarab-ci/plugin-argo-rollouts@$DIGEST" \
  --repo scarab-ci/plugin-argo-rollouts \
  --cert-identity "https://github.com/scarab-ci/plugin-argo-rollouts/.github/workflows/image.yml@refs/tags/v$VERSION"
```

Add `--predicate-type https://cyclonedx.org/bom` to check the SBOMs instead, and
`--format json` to get their text.

Images of main (`edge`, `sha-<commit>`) are signed too, with `@refs/heads/main`
at the end of the identity. A release is built again from the same commit, so its
digest is not the one of `sha-<commit>`. `sha-<commit>` is set before the image
is signed, and stays when the signing fails. `candidate-v<version>` is a
release's image before its scan: do not install it.

A release is scanned for known CVEs before its version tag is set, and the newest
release every Monday (`.github/workflows/image-scan.yml`).

## Develop

```sh
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
node --check ui/app.js
node --check ui/links.js
node --test ui/links.test.mjs
docker build -t plugin-argo-rollouts .
```

The tests run the plugin against a fake broker and a fake Kubernetes API,
both in process: no cluster and no network calls. `ui/links.js` holds the
page's "Open in Argo Rollouts" rule (whether the button shows, and its
path); `node --test` runs its tests, with no browser. The `scarab-plugin`
dev-dependency (the manifest types and the read-rule matcher Scarab's broker
uses) points at Scarab's `feat/framed-plugin-ui` branch (Cargo.lock pins
the commit) until a Scarab release has the manifest's `ui` field; then it is
pinned to that release's tag.

`tests/fixtures/broker_routes.json` lists the broker routes this plugin
calls, and `tests/broker_routes.rs` checks it calls no others and that every
read is one of `manifest.json`'s read rules.

The page (`ui/`) is plain HTML, CSS and JavaScript with no build step. It
runs in a sandboxed frame with an opaque origin under a CSP that allows
script, style and requests only from its own base: no inline scripts, no
other sites, no storage. Its colours and fonts are Scarab's theme tokens,
which the parent sends in `scarab:context`. A frame may load fonts only from
its own base, so the plugin serves the Inter and JetBrains Mono files the
Scarab web UI uses, under `/ui/fonts/`. The static files are readable
by anyone who knows the installation id, so they hold no secrets; the data
comes from `/ui/api/data`, which Scarab calls with the viewer's frame token
and the frame context header.

The frame and the Run page talk over the `scarab-frame/1` bridge, each
message `{type, v: 1, …}`:

| Message | From | What it does |
|---|---|---|
| `scarab:ready` | frame | asks for the context |
| `scarab:context` | Run page | the theme, the step's gate state, the frame token, and `links`: the names of the links an admin has set |
| `scarab:resize` | frame | the page's height |
| `scarab:open-link` | frame | `{link: "dashboard", path: "/rollouts/rollout/<namespace>/<name>"}`: asks the Run page to open the path under the `dashboard` link's address |
| `scarab:token-refused` | frame | `api/data` answered 401; sent at most once in 10 s, and the frame waits for the next `scarab:context` |

The gate states the page reads are `open`, `passed`, `failed`, `expired` and
`cancelled`. It shows any other state as ended, without saying how.

### Release

Tag `v<version>` on `main`. The tag's `image` run builds, scans and signs the
image, and then tags it `<version>`, `<major>.<minor>` and `latest`. When the
scan finds a critical CVE with a fix, or a base image past its end of life, the
run fails and no version tag is set. Fix it on `main` and tag the next version.

## License

AGPL-3.0-only, as Scarab.

The page's fonts in `ui/fonts/` are not under the AGPL: Inter (Copyright 2016
The Inter Project Authors) and JetBrains Mono (Copyright 2020 The JetBrains
Mono Project Authors), both under the SIL Open Font License 1.1. The licence
texts are beside them, `OFL-Inter.txt` and `OFL-JetBrainsMono.txt`. The files
are the latin subsets from `@fontsource/inter` and `@fontsource/jetbrains-mono`
5.2.8.

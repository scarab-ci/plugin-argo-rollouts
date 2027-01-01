# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
#
# The Argo Rollouts plugin for Scarab. An org admin installs it like any
# plugin: manifest.json from this repository at a commit, and this image
# pinned by digest. The plugin runtime runs it in the `scarab-plugins`
# namespace under the restricted Pod Security profile.
# .github/workflows/image.yml publishes it as
# ghcr.io/scarab-ci/plugin-argo-rollouts.
#
# Distroless, uid 65532, nothing but the binary, libc and CA roots; the
# page's files (ui/) are compiled into the binary. It runs on the read-only
# root the runtime sets. It writes only under /data, and only when the
# installation mounts a volume there (gate snapshots); without one it keeps
# them in memory. It has no shell.
#
#   docker build -t plugin-argo-rollouts .

# --- builder ---------------------------------------------------------------
# The version of rust-toolchain.toml. Every image here is pinned by digest.
FROM rust:1.97.0-trixie@sha256:b92b8c8574f8f3b207fcb0912fb3e2de4041580b5934d90312d53938c9a038a9 AS chef

RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Pin the toolchain before the sources so it caches independently.
COPY rust-toolchain.toml ./
RUN rustc --version
RUN cargo install cargo-chef --locked --version 0.1.78

# cargo-auditable writes the list of crates into the binary. Without it an SBOM
# or a CVE scan of this image sees the Debian packages and no crate.
ADD --checksum=sha256:fb53604bb3adb21bf08e2ba8277a9b6aa33e3d67345adf53f9889a71b3978cf2 \
    https://static.crates.io/crates/cargo-auditable/cargo-auditable-0.7.8.crate /tmp/cargo-auditable.crate
RUN tar -xzf /tmp/cargo-auditable.crate -C /tmp \
    && cargo install --locked --path /tmp/cargo-auditable-0.7.8 \
    && rm -rf /tmp/cargo-auditable*

# Dependency caching (cargo-chef): the cooked dependency graph is a layer
# keyed only by the manifest and lockfile, so a source-only change reuses it.
FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY ui ./ui
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY ui ./ui

RUN cargo auditable build --release --locked --bin scarab-plugin-argo-rollouts \
    && readelf --sections --wide target/release/scarab-plugin-argo-rollouts | grep -q '\.dep-v0' \
    && cp target/release/scarab-plugin-argo-rollouts /usr/local/bin/scarab-plugin-argo-rollouts

# --- the plugin image ------------------------------------------------------
# Debian 13 distroless `cc`, matching the trixie builder's glibc. Everything
# is rustls (no OpenSSL); CA roots are there for an https broker.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd AS plugin
COPY --from=builder /usr/local/bin/scarab-plugin-argo-rollouts /usr/local/bin/scarab-plugin-argo-rollouts
# Numeric, so `runAsNonRoot` can verify it without resolving a name.
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/scarab-plugin-argo-rollouts"]

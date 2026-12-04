//! The Argo Rollouts plugin for Scarab.
//!
//! It runs in its own Pod in the `scarab-plugins` namespace and reaches only
//! the CredentialBroker. It reads the Kubernetes API through the broker's
//! read proxy, under the read rules `manifest.json` declares; the cluster
//! token is the broker's, never this process's.
//!
//! - [`gate`]: the `wait-rollout` gate: pass when the Rollout runs the
//!   image as its stable, Healthy revision; fail when Argo aborts the
//!   update or reports the spec invalid; wait while it is Degraded.
//! - [`ui`]: the page Scarab shows below that gate's step, in a sandboxed
//!   frame: the traffic split with the Rollout's own steps, and its
//!   analysis checks. Read-only.
//! - [`kube`]: the Kubernetes objects it reads; [`view`]: what the page
//!   shows of them; [`snapshots`]: what it keeps once a gate has ended.
//! - [`broker`]: the broker client; [`standby`]: the process.
//!
//! This crate depends on no `scarab-*` crate: what it knows of Scarab is the
//! broker's HTTP contract, the gate API and the frame context header.

pub mod broker;
pub mod config;
pub mod gate;
pub mod kube;
pub mod snapshots;
pub mod standby;
pub mod ui;
pub mod view;

pub use config::Config;
pub use standby::run;

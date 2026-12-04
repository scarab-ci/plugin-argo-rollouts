//! The plugin process: its page's HTTP server ([`crate::ui`]) and a loop
//! that, every [`Config::check_interval`], checks the broker knows who it
//! is and the Kubernetes API answers through the read proxy (`GET
//! /version`), and, with an api token, answers its open `wait-rollout`
//! waits every [`Config::gate_interval`] ([`crate::gate`]). Every
//! [`crate::snapshots::PRUNE_INTERVAL`] it removes old snapshot files. A failure is
//! logged and tried again, never fatal: a killed installation answers 403
//! until the runtime scales it to zero.

use std::net::SocketAddr;

use tokio::sync::watch;

use crate::broker::{Broker, BrokerError};
use crate::config::Config;
use crate::gate::{resolve_pass, GateApi, PassReport};
use crate::snapshots::{Snapshots, PRUNE_INTERVAL};
use crate::ui::{router, UiState};

/// What one check saw.
#[derive(Debug)]
pub struct Check {
    /// The installation the broker mapped this process's token to.
    pub installation: String,
    /// The Kubernetes API's `/version` body, as read through the proxy.
    pub kubernetes_version: serde_json::Value,
}

/// One check: `whoami`, then the Kubernetes version through the read proxy.
pub async fn check(broker: &Broker) -> Result<Check, BrokerError> {
    let me = broker.whoami().await?;
    let kubernetes_version = broker.kube_get("/version", &[]).await?;
    Ok(Check {
        installation: me.name,
        kubernetes_version,
    })
}

/// One gate pass in the installation's own org, which the broker names.
pub async fn gates_once(
    broker: &Broker,
    api: &GateApi,
    snapshots: &Snapshots,
) -> Result<PassReport, BrokerError> {
    let me = broker.whoami().await?;
    resolve_pass(broker, api, snapshots, &me.org).await
}

/// Serve the page on `port` until `stop` turns true. A port that cannot be
/// bound is logged: the gates still work without the page.
async fn serve_ui(state: UiState, port: u16, mut stop: watch::Receiver<bool>) {
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(%addr, error = %e, "rollouts: cannot serve the page");
            return;
        }
    };
    tracing::info!(%addr, "rollouts: serving the page");
    let shutdown = async move {
        while !*stop.borrow() {
            if stop.changed().await.is_err() {
                return;
            }
        }
    };
    if let Err(e) = axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
    {
        tracing::error!(error = %e, "rollouts: the page's server stopped");
    }
}

/// Run until `stop` turns true.
pub async fn run(cfg: Config, mut stop: watch::Receiver<bool>) -> Result<(), String> {
    let broker = Broker::new(&cfg.broker_url, cfg.token_file.clone(), cfg.request_timeout)?;
    let api = cfg
        .api_token_file
        .clone()
        .map(|file| {
            GateApi::new(&cfg.broker_url, file, cfg.request_timeout)
                .map(|api| api.with_namespaces(cfg.namespaces.clone()))
        })
        .transpose()?;
    let snapshots = Snapshots::open(cfg.data_dir.as_deref()).await;
    let ui = tokio::spawn(serve_ui(
        UiState::new(broker.clone(), snapshots.clone(), cfg.dashboard_url.clone())
            .with_namespaces(cfg.namespaces.clone()),
        cfg.ui_port,
        stop.clone(),
    ));
    let tick = match &api {
        Some(_) => cfg.gate_interval.min(cfg.check_interval),
        None => cfg.check_interval,
    };
    let mut last_check: Option<std::time::Instant> = None;
    // `Snapshots::open` pruned at start.
    let mut last_prune = std::time::Instant::now();
    // Each open wait's last reason, so a wait is logged when its reason
    // changes, not every pass.
    let mut waiting_why = std::collections::BTreeMap::<String, String>::new();
    loop {
        if last_check.is_none_or(|t| t.elapsed() >= cfg.check_interval) {
            last_check = Some(std::time::Instant::now());
            match check(&broker).await {
                Ok(c) => tracing::info!(
                    installation = %c.installation,
                    kubernetes_version = %c.kubernetes_version,
                    "rollouts: broker and Kubernetes API reachable"
                ),
                Err(e) => {
                    tracing::warn!(error = %e, status = ?e.status(), "rollouts: check failed")
                }
            }
        }
        if last_prune.elapsed() >= PRUNE_INTERVAL {
            last_prune = std::time::Instant::now();
            let store = snapshots.clone();
            // It reads the snapshot directory: off the async workers.
            drop(tokio::task::spawn_blocking(move || store.prune()));
        }
        if let Some(api) = &api {
            match gates_once(&broker, api, &snapshots).await {
                Ok(r) => {
                    for e in &r.errors {
                        tracing::warn!(error = %e, "rollouts: a gate wait was not answered");
                    }
                    if !(r.released.is_empty() && r.failed.is_empty()) {
                        tracing::info!(released = ?r.released, failed = ?r.failed, "rollouts: gates answered");
                    }
                    for (gate, why) in &r.waiting_why {
                        if waiting_why.get(gate) != Some(why) {
                            tracing::info!(%gate, %why, "rollouts: gate waiting");
                        }
                    }
                    waiting_why = r.waiting_why;
                }
                Err(e) => {
                    tracing::warn!(error = %e, status = ?e.status(), "rollouts: gate pass failed")
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(tick) => {}
            _ = stop.changed() => {}
        }
        if *stop.borrow() {
            let _ = ui.await;
            return Ok(());
        }
    }
}

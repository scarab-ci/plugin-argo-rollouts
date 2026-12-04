//! `scarab-plugin-argo-rollouts`: the plugin process ([`scarab_plugin_argo_rollouts::standby`]).
//! Configuration is the Pod's environment
//! ([`scarab_plugin_argo_rollouts::Config::from_env`]); logs are JSON lines on
//! stdout (`RUST_LOG` filters, default `info`).
//!
//! SIGTERM (a kill switch scaling the Deployment to zero, an upgrade, a node
//! drain) stops the loop and the page's server and exits 0. The process
//! keeps the snapshots of ended gates in memory, and under `/data` when the
//! installation mounts a volume there.

use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = match scarab_plugin_argo_rollouts::Config::from_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::error!(error = %e, "rollouts: bad configuration");
            std::process::exit(2);
        }
    };
    tracing::info!(
        broker = %cfg.broker_url,
        token_file = %cfg.token_file.display(),
        ui_port = cfg.ui_port,
        snapshots_on_disk = cfg.data_dir.is_some(),
        "rollouts: starting"
    );

    let (stop_tx, stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        wait_for_signal().await;
        tracing::info!("rollouts: signal received; stopping");
        let _ = stop_tx.send(true);
    });

    if let Err(e) = scarab_plugin_argo_rollouts::run(cfg, stop_rx).await {
        tracing::error!(error = %e, "rollouts: cannot run");
        std::process::exit(1);
    }
}

#[cfg(unix)]
async fn wait_for_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

//! The plugin's configuration, from its environment.
//!
//! Core sets its own variables on a Plugin Pod last, so no config value can
//! re-aim them: `SCARAB_BROKER_URL` and `SCARAB_BROKER_TOKEN_FILE` always;
//! `SCARAB_API_TOKEN_FILE` for an installation that resolves gates (with it,
//! the plugin answers its `wait-rollout` gates); `SCARAB_ENDPOINT_PORT` for
//! one that serves HTTP (its page). The config keys an admin may set are
//! `ROLLOUTS_DASHBOARD_URL` and `ALLOWED_NAMESPACES`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use crate::kube::is_object_name;

/// Where the kubelet projects the broker token, if the env does not say.
pub const DEFAULT_TOKEN_FILE: &str = "/var/run/secrets/scarab/broker/token";
/// The port core forwards `/ui/*` to when the env does not name one (core's
/// `PLUGIN_ENDPOINT_PORT`).
pub const DEFAULT_UI_PORT: u16 = 8080;
/// Where an installation's PersistentVolumeClaim is mounted when it has one
/// (core's `DEFAULT_PLUGIN_STORAGE_MOUNT_PATH`). Snapshots are kept there
/// when the directory exists.
pub const DEFAULT_DATA_DIR: &str = "/data";

/// The env variable core sets the page's port in (core's
/// `PLUGIN_ENV_ENDPOINT_PORT`).
pub const ENV_ENDPOINT_PORT: &str = "SCARAB_ENDPOINT_PORT";
/// The config key naming the Argo Rollouts dashboard's base URL.
pub const ENV_DASHBOARD_URL: &str = "ROLLOUTS_DASHBOARD_URL";
/// The config key listing the namespaces the gate and the page may read.
pub const ENV_ALLOWED_NAMESPACES: &str = "ALLOWED_NAMESPACES";

/// The namespaces whose Rollouts the gate and the page may read
/// (`ALLOWED_NAMESPACES`): every namespace the cluster token can read when
/// the key is absent. A key that is set but names no namespace refuses to
/// start. A wait or a page naming another namespace is refused before any
/// read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Namespaces(Option<BTreeSet<String>>);

impl Namespaces {
    /// Every namespace the cluster token can read.
    pub fn any() -> Self {
        Self(None)
    }

    /// Only `names`.
    pub fn only<S: Into<String>>(names: impl IntoIterator<Item = S>) -> Self {
        Self(Some(names.into_iter().map(Into::into).collect()))
    }

    /// A comma-separated list of namespace names. A list that names none
    /// (`,`) is refused, so a value set by mistake never allows every
    /// namespace.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut names = BTreeSet::new();
        for name in raw.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if !is_object_name(name) {
                return Err(format!(
                    "{ENV_ALLOWED_NAMESPACES}: {name:?} is not a namespace name"
                ));
            }
            names.insert(name.to_string());
        }
        if names.is_empty() {
            return Err(format!("{ENV_ALLOWED_NAMESPACES} names no namespace"));
        }
        Ok(Self(Some(names)))
    }

    /// May a Rollout in `namespace` be read?
    pub fn allows(&self, namespace: &str) -> bool {
        self.0
            .as_ref()
            .is_none_or(|names| names.contains(namespace))
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The broker, by IP (a Plugin has no DNS).
    pub broker_url: String,
    pub token_file: PathBuf,
    /// How often the plugin checks it can still reach the broker and the
    /// Kubernetes API.
    pub check_interval: Duration,
    /// The `scarab-api` token file, when the installation resolves gates.
    pub api_token_file: Option<PathBuf>,
    /// How often the plugin asks for its open gate waits.
    pub gate_interval: Duration,
    /// Every request.
    pub request_timeout: Duration,
    /// The port the page is served on.
    pub ui_port: u16,
    /// The Argo Rollouts dashboard (`https://rollouts.example.com`), for
    /// the page's "Open in Argo Rollouts" link. `None`: no link.
    pub dashboard_url: Option<String>,
    /// Where snapshots are written; `None`: memory only.
    pub data_dir: Option<PathBuf>,
    /// The namespaces the gate and the page may read.
    pub namespaces: Namespaces,
}

impl Config {
    /// The production defaults around a broker URL and token file.
    pub fn new(broker_url: impl Into<String>, token_file: impl Into<PathBuf>) -> Self {
        Self {
            broker_url: broker_url.into(),
            token_file: token_file.into(),
            check_interval: Duration::from_secs(60),
            api_token_file: None,
            gate_interval: Duration::from_secs(15),
            request_timeout: Duration::from_secs(30),
            ui_port: DEFAULT_UI_PORT,
            dashboard_url: None,
            data_dir: None,
            namespaces: Namespaces::any(),
        }
    }

    pub fn from_env() -> Result<Self, String> {
        let mut cfg = Self::from_lookup(|k| std::env::var(k).ok())?;
        let data = PathBuf::from(DEFAULT_DATA_DIR);
        if data.is_dir() {
            cfg.data_dir = Some(data);
        }
        Ok(cfg)
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let set = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let broker_url = set("SCARAB_BROKER_URL").ok_or("SCARAB_BROKER_URL is not set")?;
        if !is_http_url(&broker_url) {
            return Err(format!(
                "SCARAB_BROKER_URL must be an http(s) URL, got {broker_url:?}"
            ));
        }
        let token_file =
            set("SCARAB_BROKER_TOKEN_FILE").unwrap_or_else(|| DEFAULT_TOKEN_FILE.into());
        let mut cfg = Self::new(broker_url, token_file);
        cfg.api_token_file = set("SCARAB_API_TOKEN_FILE").map(PathBuf::from);
        if let Some(port) = set(ENV_ENDPOINT_PORT) {
            cfg.ui_port = port
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("{ENV_ENDPOINT_PORT} must be a port, got {port:?}"))?;
        }
        if let Some(url) = set(ENV_DASHBOARD_URL) {
            if !is_http_url(&url) || url.contains(['?', '#']) {
                return Err(format!(
                    "{ENV_DASHBOARD_URL} must be an http(s) URL without a query, got {url:?}"
                ));
            }
            cfg.dashboard_url = Some(url.trim_end_matches('/').to_string());
        }
        // Read raw: only an absent key means every namespace. A key that is
        // set but blank (`ALLOWED_NAMESPACES=`) refuses to start, so a value
        // lost in templating never allows every namespace.
        if let Some(list) = get(ENV_ALLOWED_NAMESPACES) {
            cfg.namespaces = Namespaces::parse(&list)?;
        }
        Ok(cfg)
    }
}

fn is_http_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn the_env_names_the_broker_and_the_defaults_fill_the_rest() {
        assert!(Config::from_lookup(env(&[])).is_err());
        assert!(Config::from_lookup(env(&[("SCARAB_BROKER_URL", "10.0.0.1:8090")])).is_err());
        let cfg =
            Config::from_lookup(env(&[("SCARAB_BROKER_URL", "http://10.0.0.1:8090")])).unwrap();
        assert_eq!(cfg.token_file, PathBuf::from(DEFAULT_TOKEN_FILE));
        assert_eq!(cfg.api_token_file, None);
        assert_eq!(cfg.ui_port, DEFAULT_UI_PORT);
        assert_eq!(cfg.dashboard_url, None);
        assert_eq!(cfg.namespaces, Namespaces::any());
        assert!(cfg.namespaces.allows("anything"));
    }

    #[test]
    fn allowed_namespaces_is_a_list_of_namespace_names() {
        let cfg = Config::from_lookup(env(&[
            ("SCARAB_BROKER_URL", "http://10.0.0.1:8090"),
            ("ALLOWED_NAMESPACES", " payments, checkout ,"),
        ]))
        .unwrap();
        assert_eq!(cfg.namespaces, Namespaces::only(["checkout", "payments"]));
        assert!(cfg.namespaces.allows("payments"));
        assert!(!cfg.namespaces.allows("kube-system"));
        for bad in [",", " , ", "payments,Kube-System", "a/b"] {
            assert!(Namespaces::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn allowed_namespaces_set_but_blank_refuses_to_start() {
        for blank in ["", "   ", "\t"] {
            let pairs: &'static [(&'static str, &'static str)] = Box::leak(Box::new([
                ("SCARAB_BROKER_URL", "http://10.0.0.1:8090"),
                ("ALLOWED_NAMESPACES", blank),
            ]));
            let err = Config::from_lookup(env(pairs)).unwrap_err();
            assert!(err.contains("ALLOWED_NAMESPACES"), "{blank:?}: {err}");
        }
    }

    #[test]
    fn the_port_and_the_dashboard_come_from_the_env() {
        let cfg = Config::from_lookup(env(&[
            ("SCARAB_BROKER_URL", "http://10.0.0.1:8090"),
            ("SCARAB_ENDPOINT_PORT", "9090"),
            ("ROLLOUTS_DASHBOARD_URL", "https://rollouts.example.com/"),
        ]))
        .unwrap();
        assert_eq!(cfg.ui_port, 9090);
        assert_eq!(
            cfg.dashboard_url.as_deref(),
            Some("https://rollouts.example.com")
        );
        for bad in [
            ("SCARAB_ENDPOINT_PORT", "http"),
            ("SCARAB_ENDPOINT_PORT", "0"),
            ("ROLLOUTS_DASHBOARD_URL", "javascript:alert(1)"),
            ("ROLLOUTS_DASHBOARD_URL", "https://r.example.com/?x=1"),
        ] {
            let pairs: &'static [(&'static str, &'static str)] = Box::leak(Box::new([
                ("SCARAB_BROKER_URL", "http://10.0.0.1:8090"),
                bad,
            ]));
            assert!(Config::from_lookup(env(pairs)).is_err(), "{bad:?}");
        }
    }
}

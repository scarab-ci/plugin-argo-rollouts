//! `manifest.json` is what an org admin installs this plugin with: it must
//! parse as core's `PluginManifest` and pass its checks, declare the
//! `wait-rollout` gate with the inputs the plugin reads and the output it
//! sends, contribute its page below that gate's step, and declare the link
//! slot the page's "Open in Argo Rollouts" opens.

use scarab_plugin::{PluginCapability, PluginManifest, UiExtensionPoint};
use scarab_plugin_argo_rollouts::gate::WAIT_ROLLOUT;
use scarab_plugin_argo_rollouts::ui::STEP_PANEL;

#[test]
fn the_manifest_is_a_valid_plugin_manifest() {
    let manifest: PluginManifest =
        serde_json::from_str(include_str!("../manifest.json")).expect("a PluginManifest");
    manifest.validate().expect("a valid manifest");
    assert_eq!(manifest.plugin, "argo-rollouts");
    let gate = &manifest.gates[WAIT_ROLLOUT];
    let inputs: Vec<&str> = gate
        .interface
        .inputs
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(inputs, ["namespace", "rollout", "image"]);
    let outputs: Vec<&str> = gate
        .interface
        .outputs
        .iter()
        .map(|o| o.name.as_str())
        .collect();
    assert_eq!(outputs, ["revision"]);
    assert_eq!(manifest.config_keys, ["ALLOWED_NAMESPACES"]);
}

#[test]
fn the_manifest_declares_the_dashboard_link_the_page_opens() {
    // Read as JSON: the page names the slot by this string (`DASHBOARD` in
    // `ui/app.js`). Its only connection is the cluster's API server, so the
    // admin's bind form starts empty.
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let links = manifest["links"].as_object().expect("a links map");
    assert_eq!(links.keys().collect::<Vec<_>>(), ["dashboard"]);
    assert!(links["dashboard"].get("prefill_from_connection").is_none());
    let app_js = include_str!("../ui/app.js");
    assert!(app_js.contains("var DASHBOARD = 'dashboard';"));
}

#[test]
fn the_manifest_contributes_the_step_page_it_serves() {
    let manifest: PluginManifest = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    assert!(manifest.has(PluginCapability::ContributeUi));
    let page = manifest
        .ui_at(UiExtensionPoint::StepPanel)
        .expect("a step_panel contribution");
    assert_eq!(UiExtensionPoint::StepPanel.as_str(), STEP_PANEL);
    assert_eq!(page.entry, "step.html");
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("ui")
        .join(&page.entry)
        .is_file());
    assert_eq!(manifest.ui.len(), 1, "only the step page");
}

#[test]
fn every_read_rule_is_a_get() {
    let manifest: PluginManifest = serde_json::from_str(include_str!("../manifest.json")).unwrap();
    let slot = &manifest.connections[0];
    assert_eq!(slot.name, "kubernetes");
    assert!(slot.read_rules.iter().all(|r| r.method == "GET"));
}

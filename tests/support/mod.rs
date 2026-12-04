//! What the plugin's tests share: the fake Kubernetes API and a fake of
//! core's broker listener in front of it. Each test binary uses part of it.
#![allow(dead_code)]

pub mod fake_broker;
pub mod fake_kube;
pub mod world;

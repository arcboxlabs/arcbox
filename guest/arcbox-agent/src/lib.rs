//! Library exports for integration testing.
//!
//! The production entry point remains `src/main.rs`. This library module only
//! re-exports components needed by Linux integration tests.

mod rpc;

#[cfg(target_os = "linux")]
pub mod config;
pub mod container_ca;
pub mod containerd;
pub mod dns;
pub mod dns_server;
pub mod docker_config;
mod iptables;
pub mod kubernetes_services;
pub mod memory_pressure;
pub mod memory_reclaim;
pub mod metadata_migrate;
pub mod publish_mirror;
#[cfg(target_os = "linux")]
pub mod sandbox;
pub mod stats;
pub mod storage_probe;
pub mod volume_icon;

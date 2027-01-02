//! Linux implementation of the Guest Agent.
//!
//! Listens on vsock and dispatches RPC requests on the Linux guest.
//! Non-Linux platforms use the stub in `super::stub`.

mod agent;
mod btrfs;
mod cmdline;
mod disk;
mod kubernetes;
mod machine_exec;
mod machine_export;
mod memory_pressure;
mod memory_reclaim;
mod metadata_volume;
mod probe;
mod proxy;
pub(super) mod rpc;
mod runtime;
mod runtime_cache;
mod sandbox;
mod stats;
mod storage_check;
mod storage_docker_probe;
mod storage_health;
mod storage_volume;
mod system_info;
mod vsock;

pub use agent::Agent;
pub use cmdline::container_network;
pub use vsock::accept_host_only;

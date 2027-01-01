//! Outbound egress policy translation and lifecycle hook for Host Sandboxes (`V-05`).
//!
//! Bridges `arcbox-computer-runtime`'s transport-free [`SandboxEgressPolicy`]
//! onto both macOS host sandbox backends:
//! - [`HostNetwork::set_vm_egress_policy`] / [`HostNetwork::clear_vm_egress_policy`]
//!   (`arcbox_net::darwin::guest_nat::EgressPolicy`), consumed when `HostNetwork`
//!   activates an in-process VZ userspace datapath;
//! - [`HvDriver::set_vm_egress_policy`] / [`HvDriver::clear_vm_egress_policy`]
//!   (`arcbox_hv_driver::EgressPolicy`), passed to each spawned `arcbox-hv-vmm`
//!   sandbox process on HV.

use std::sync::Arc;

use arcbox_computer_runtime::{
    ComputerError, SandboxEgressContext, SandboxEgressPolicy, SandboxNetworkPolicyHook,
};
use arcbox_host_net::{EgressPolicy as HostNetEgressPolicy, HostNetwork};
use arcbox_hv_driver::{EgressPolicy as HvEgressPolicy, HvDriver};
use arcbox_vm_driver::VmId;
use arcbox_vm_driver::net::NetworkLease;
use async_trait::async_trait;

/// Translates a runtime [`SandboxEgressPolicy`] into `arcbox-host-net`'s
/// [`HostNetEgressPolicy`] (`arcbox_net::darwin::guest_nat::EgressPolicy`).
#[must_use]
pub fn to_host_net_egress_policy(policy: &SandboxEgressPolicy) -> HostNetEgressPolicy {
    match policy {
        SandboxEgressPolicy::Disabled => HostNetEgressPolicy::Disabled,
        SandboxEgressPolicy::Restricted {
            allow_host,
            allow_host_ports,
            allow_local_network,
        } => HostNetEgressPolicy::SandboxRestricted {
            allow_host: *allow_host,
            allow_host_ports: allow_host_ports.clone(),
            allow_local_network: *allow_local_network,
        },
    }
}

/// Translates a runtime [`SandboxEgressPolicy`] into `arcbox-hv-driver`'s
/// [`HvEgressPolicy`].
#[must_use]
pub fn to_hv_egress_policy(policy: &SandboxEgressPolicy) -> HvEgressPolicy {
    match policy {
        SandboxEgressPolicy::Disabled => HvEgressPolicy::Disabled,
        SandboxEgressPolicy::Restricted {
            allow_host,
            allow_host_ports,
            allow_local_network,
        } => HvEgressPolicy::SandboxRestricted {
            allow_host: *allow_host,
            allow_host_ports: allow_host_ports.clone(),
            allow_local_network: *allow_local_network,
        },
    }
}

/// Lifecycle hook pushing per-sandbox outbound egress policies to both
/// [`HostNetwork`] (VZ) and [`HvDriver`] (HV).
pub struct HostSandboxEgressHook {
    network: Arc<HostNetwork>,
    hv_driver: Option<Arc<HvDriver>>,
}

impl HostSandboxEgressHook {
    pub const fn new(network: Arc<HostNetwork>, hv_driver: Option<Arc<HvDriver>>) -> Self {
        Self { network, hv_driver }
    }

    fn set_policy(
        &self,
        sandbox_id: &str,
        policy: &SandboxEgressPolicy,
    ) -> Result<(), ComputerError> {
        let vm_id = VmId::new(sandbox_id).map_err(ComputerError::from)?;
        self.network
            .set_vm_egress_policy(&vm_id, to_host_net_egress_policy(policy));
        if let Some(hv) = &self.hv_driver {
            hv.set_vm_egress_policy(&vm_id, to_hv_egress_policy(policy));
        }
        Ok(())
    }

    fn clear_policy(&self, sandbox_id: &str) {
        if let Ok(vm_id) = VmId::new(sandbox_id) {
            self.network.clear_vm_egress_policy(&vm_id);
            if let Some(hv) = &self.hv_driver {
                hv.clear_vm_egress_policy(&vm_id);
            }
        }
    }
}

#[async_trait]
impl SandboxNetworkPolicyHook for HostSandboxEgressHook {
    async fn prepare_egress_policy(
        &self,
        sandbox_id: &str,
        _lease: Option<&NetworkLease>,
        policy: &SandboxEgressPolicy,
    ) -> arcbox_computer_runtime::Result<()> {
        self.set_policy(sandbox_id, policy)
    }

    async fn apply_egress_policy(
        &self,
        ctx: &SandboxEgressContext,
    ) -> arcbox_computer_runtime::Result<()> {
        self.set_policy(&ctx.sandbox_id, &ctx.policy)
    }

    async fn remove_egress_policy(&self, sandbox_id: &str) -> arcbox_computer_runtime::Result<()> {
        self.clear_policy(sandbox_id);
        Ok(())
    }
}

#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod mock_driver;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use arcbox_host_net::{DatapathPlacement, DatapathServices, NoDns, Pool};

    use super::*;

    #[tokio::test]
    async fn translates_and_synchronizes_all_egress_variants_on_host_net_and_hv_driver() {
        let pool = Pool::new([10, 200, 0, 0].into(), 16).unwrap();
        let network = Arc::new(HostNetwork::new(
            pool,
            DatapathPlacement::Network,
            DatapathServices::default(),
            Arc::new(NoDns),
        ));
        let hv = Arc::new(HvDriver::new(
            PathBuf::from("/nonexistent/arcbox-hv-vmm"),
            true,
        ));
        let hook = HostSandboxEgressHook::new(Arc::clone(&network), Some(Arc::clone(&hv)));
        let vm = VmId::new("sbx-egress").unwrap();

        let cases = [
            (
                SandboxEgressPolicy::Disabled,
                HostNetEgressPolicy::Disabled,
                HvEgressPolicy::Disabled,
            ),
            (
                SandboxEgressPolicy::restricted_default(),
                HostNetEgressPolicy::sandbox_restricted(),
                HvEgressPolicy::sandbox_restricted(),
            ),
            (
                SandboxEgressPolicy::Restricted {
                    allow_host: true,
                    allow_host_ports: BTreeSet::new(),
                    allow_local_network: false,
                },
                HostNetEgressPolicy::sandbox_restricted().with_allow_host(true),
                HvEgressPolicy::sandbox_restricted().with_allow_host(true),
            ),
            (
                SandboxEgressPolicy::Restricted {
                    allow_host: false,
                    allow_host_ports: BTreeSet::from([3000, 8080]),
                    allow_local_network: false,
                },
                HostNetEgressPolicy::sandbox_restricted().with_allow_host_ports([3000, 8080]),
                HvEgressPolicy::sandbox_restricted().with_allow_host_ports([3000, 8080]),
            ),
            (
                SandboxEgressPolicy::Restricted {
                    allow_host: false,
                    allow_host_ports: BTreeSet::new(),
                    allow_local_network: true,
                },
                HostNetEgressPolicy::sandbox_restricted().with_allow_local_network(true),
                HvEgressPolicy::sandbox_restricted().with_allow_local_network(true),
            ),
        ];

        for (runtime_policy, expected_net, expected_hv) in cases {
            hook.prepare_egress_policy(vm.as_str(), None, &runtime_policy)
                .await
                .unwrap();
            assert_eq!(network.vm_egress_policy(&vm), expected_net);
            assert_eq!(hv.vm_egress_policy(&vm), expected_hv);

            hook.apply_egress_policy(&SandboxEgressContext {
                sandbox_id: vm.as_str().to_owned(),
                lease: None,
                nic: None,
                policy: runtime_policy,
            })
            .await
            .unwrap();
            assert_eq!(network.vm_egress_policy(&vm), expected_net);
            assert_eq!(hv.vm_egress_policy(&vm), expected_hv);

            hook.remove_egress_policy(vm.as_str()).await.unwrap();
            assert_eq!(
                network.vm_egress_policy(&vm),
                HostNetEgressPolicy::sandbox_restricted()
            );
            assert_eq!(
                hv.vm_egress_policy(&vm),
                HvEgressPolicy::sandbox_restricted()
            );
        }
    }
}

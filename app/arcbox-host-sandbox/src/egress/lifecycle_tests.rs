//! End-to-end `ComputerManager` lifecycle verification of Host Sandbox egress
//! policy enforcement on both VZ (`DatapathPlacement::Network`) and HV
//! (`DatapathPlacement::Driver` + `HvDriver`) (`V-05`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcbox_computer_runtime::{
    ComputerManager, ComputerNetworkSpec, ComputerSpec, ComputerState, NodeEnvironment, Placement,
    RestoreComputerSpec, SandboxNetworkPolicyHook, pause_reason,
};
use arcbox_host_net::{
    DatapathPlacement, DatapathServices, EgressPolicy as HostNetEgressPolicy, HostNetwork, NoDns,
    Pool,
};
use arcbox_hv_driver::{EgressPolicy as HvEgressPolicy, HvDriver};
use arcbox_snapshot::snapshot_cow::{CowBackend, CowManager, CowOptions};
use arcbox_vm_driver::{VmDriver, VmId};

use super::HostSandboxEgressHook;
use super::mock_driver::{MockAgentFactory, MockHostDriver, ObservedLaunch};
use crate::{Backend, POOL, runtime_config};

const TEST_OS_BUILD: &str = "25E5207k";

struct ComposedHostHarness {
    _dir: tempfile::TempDir,
    manager: Arc<ComputerManager>,
    network: Arc<HostNetwork>,
    hv_driver: Option<Arc<HvDriver>>,
    launches: Arc<Mutex<Vec<ObservedLaunch>>>,
}

impl ComposedHostHarness {
    fn new(backend: Backend) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sandbox");
        let images = root.join("images");
        std::fs::create_dir_all(&images).unwrap();
        let kernel = dir.path().join("kernel");
        std::fs::write(&kernel, b"fake-kernel").unwrap();
        std::fs::write(images.join("default.ext4"), vec![0_u8; 4096]).unwrap();

        let pool = Pool::new(POOL.0.into(), POOL.1).unwrap();
        let (datapath, hv_driver, has_prepare, driver_name) = match backend {
            Backend::Hv => (
                DatapathPlacement::Driver,
                Some(Arc::new(HvDriver::new(
                    PathBuf::from("/nonexistent/arcbox-hv-vmm"),
                    true,
                ))),
                true,
                "hv",
            ),
            Backend::Vz => (DatapathPlacement::Network, None, false, "vz"),
        };
        let network = Arc::new(HostNetwork::new(
            pool,
            datapath,
            DatapathServices::default(),
            Arc::new(NoDns),
        ));
        let launches = Arc::new(Mutex::new(Vec::new()));
        let driver: Arc<dyn VmDriver> = Arc::new(MockHostDriver {
            name: driver_name,
            has_prepare,
            network: Arc::clone(&network),
            hv_driver: hv_driver.clone(),
            launches: Arc::clone(&launches),
        });
        let egress_hook: Arc<dyn SandboxNetworkPolicyHook> = Arc::new(HostSandboxEgressHook::new(
            Arc::clone(&network),
            hv_driver.clone(),
        ));
        let mut placement =
            Placement::host(TEST_OS_BUILD).with_egress_hook(Arc::clone(&egress_hook));
        if backend == Backend::Vz {
            placement = placement.with_network_port_forward();
        }
        let mut cow = CowOptions::new(&root);
        cow.backend = CowBackend::Clonefile;
        let environment = NodeEnvironment {
            driver,
            network: Arc::clone(&network) as _,
            agent: Arc::new(MockAgentFactory),
            cow_manager: Arc::new(CowManager::new(cow).unwrap()),
        }
        .with_egress_hook(egress_hook);
        let config = runtime_config(&root, &kernel);
        let manager = ComputerManager::new_at(config, environment, placement)
            .unwrap()
            .into_shared();
        Self {
            _dir: dir,
            manager,
            network,
            hv_driver,
            launches,
        }
    }

    async fn await_state(&self, id: &str, target: ComputerState) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(info) = self.manager.inspect_computer(&id.to_owned())
                && info.state == target
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {id} to reach {target:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn settle_cleanups(&self) {
        for (id, token) in self.manager.pending_network_cleanups().await.unwrap() {
            let _ = self.manager.validate_network_cleanup(&id, &token).await;
            let _ = self.manager.finalize_network_cleanup(&id, &token).await;
        }
    }

    fn assert_live_policy(
        &self,
        id: &str,
        expected_net: &HostNetEgressPolicy,
        expected_hv: &HvEgressPolicy,
    ) {
        let vm = VmId::new(id).unwrap();
        assert_eq!(
            &self.network.vm_egress_policy(&vm),
            expected_net,
            "HostNetwork {id}"
        );
        if let Some(hv) = &self.hv_driver {
            assert_eq!(&hv.vm_egress_policy(&vm), expected_hv, "HvDriver {id}");
        }
    }

    fn assert_cleared(&self, id: &str) {
        self.assert_live_policy(
            id,
            &HostNetEgressPolicy::sandbox_restricted(),
            &HvEgressPolicy::sandbox_restricted(),
        );
    }

    fn last_launch(&self, id: &str) -> ObservedLaunch {
        self.launches
            .lock()
            .unwrap()
            .iter()
            .rfind(|l| l.id == id)
            .cloned()
            .unwrap_or_else(|| panic!("missing launch record for {id}"))
    }
}

fn policy_cases() -> [(
    &'static str,
    ComputerNetworkSpec,
    HostNetEgressPolicy,
    HvEgressPolicy,
); 5] {
    let tap = |allow_host: bool, ports: &[u16], lan: bool| {
        (
            ComputerNetworkSpec {
                mode: "tap".into(),
                allow_host,
                allow_host_ports: ports.iter().copied().collect(),
                allow_local_network: lan,
            },
            HostNetEgressPolicy::sandbox_restricted()
                .with_allow_host(allow_host)
                .with_allow_host_ports(ports.iter().copied())
                .with_allow_local_network(lan),
            HvEgressPolicy::sandbox_restricted()
                .with_allow_host(allow_host)
                .with_allow_host_ports(ports.iter().copied())
                .with_allow_local_network(lan),
        )
    };
    let (d_s, d_n, d_h) = tap(false, &[], false);
    let (h_s, h_n, h_h) = tap(true, &[], false);
    let (p_s, p_n, p_h) = tap(false, &[3000, 8080], false);
    let (l_s, l_n, l_h) = tap(false, &[], true);
    [
        (
            "none",
            ComputerNetworkSpec {
                mode: "none".into(),
                ..Default::default()
            },
            HostNetEgressPolicy::Disabled,
            HvEgressPolicy::Disabled,
        ),
        ("default", d_s, d_n, d_h),
        ("host", h_s, h_n, h_h),
        ("ports", p_s, p_n, p_h),
        ("lan", l_s, l_n, l_h),
    ]
}

#[tokio::test]
async fn vz_and_hv_enforce_and_clear_all_egress_policies_across_boot_pause_resume_restore_and_remove()
 {
    let cases = policy_cases();

    for backend in [Backend::Vz, Backend::Hv] {
        for (slug, net_spec, expected_net, expected_hv) in &cases {
            let harness = ComposedHostHarness::new(backend);
            let id = format!("sbx-{slug}");
            let networked = net_spec.mode != "none";

            // 1. Cold boot applies the exact policy before datapath activation & VM boot.
            harness
                .manager
                .create_computer(ComputerSpec {
                    id: Some(id.clone()),
                    network: net_spec.clone(),
                    ..Default::default()
                })
                .await
                .unwrap();
            harness.await_state(&id, ComputerState::Ready).await;
            harness.assert_live_policy(&id, expected_net, expected_hv);
            let boot_launch = harness.last_launch(&id);
            assert!(!boot_launch.is_restore);
            assert_eq!(&boot_launch.net_policy, expected_net);
            if backend == Backend::Hv {
                assert_eq!(boot_launch.hv_policy.as_ref(), Some(expected_hv));
            } else {
                assert_eq!(boot_launch.vz_datapath_active, networked);
            }

            // 2. Pause clears active egress policy; Resume re-applies before activate/restore.
            harness.manager.pause_computer(&id).await.unwrap();
            harness.await_state(&id, ComputerState::Paused).await;
            harness.settle_cleanups().await;
            harness.assert_cleared(&id);

            harness
                .manager
                .resume_computer(&id, pause_reason::RESUME)
                .await
                .unwrap();
            harness.await_state(&id, ComputerState::Ready).await;
            harness.assert_live_policy(&id, expected_net, expected_hv);
            let resume_launch = harness.last_launch(&id);
            assert!(resume_launch.is_restore);
            assert_eq!(&resume_launch.net_policy, expected_net);

            // 3. Checkpoint + Restore (warm-pool refill + custom-policy pool bypass + offline).
            let snap = harness
                .manager
                .checkpoint_computer(&id, format!("snap-{slug}"), HashMap::new())
                .await
                .unwrap();
            let clone1 = format!("{id}-r1");
            harness
                .manager
                .restore_computer(RestoreComputerSpec {
                    id: Some(clone1.clone()),
                    snapshot_id: snap.snapshot_id.clone(),
                    network_override: networked,
                    ..Default::default()
                })
                .await
                .unwrap();
            harness.await_state(&clone1, ComputerState::Ready).await;
            harness.assert_live_policy(&clone1, expected_net, expected_hv);

            tokio::time::sleep(Duration::from_millis(15)).await;
            let clone2 = format!("{id}-r2");
            harness
                .manager
                .restore_computer(RestoreComputerSpec {
                    id: Some(clone2.clone()),
                    snapshot_id: snap.snapshot_id.clone(),
                    network_override: networked,
                    ..Default::default()
                })
                .await
                .unwrap();
            harness.await_state(&clone2, ComputerState::Ready).await;
            harness.assert_live_policy(&clone2, expected_net, expected_hv);

            // Restoring a host checkpoint with `network_override: false` preserves
            // the checkpoint's network mode and egress policy (VZ/HV require the
            // restored NIC list to match the checkpoint).
            let inherited = format!("{id}-inherit");
            harness
                .manager
                .restore_computer(RestoreComputerSpec {
                    id: Some(inherited.clone()),
                    snapshot_id: snap.snapshot_id,
                    network_override: false,
                    ..Default::default()
                })
                .await
                .unwrap();
            harness.await_state(&inherited, ComputerState::Ready).await;
            harness.assert_live_policy(&inherited, expected_net, expected_hv);

            // 4. Remove clears per-VM policies from both HostNetwork and HvDriver.
            for target in [&id, &clone1, &clone2, &inherited] {
                harness.manager.remove_computer(target, true).await.unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while harness.manager.inspect_computer(target).is_ok() {
                    assert!(tokio::time::Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                harness.settle_cleanups().await;
                harness.assert_cleared(target);
            }
        }
    }
}

#[tokio::test]
async fn warm_template_create_restores_apply_caller_egress_overrides_on_vz_and_hv() {
    for backend in [Backend::Vz, Backend::Hv] {
        let harness = ComposedHostHarness::new(backend);
        // Seed warm template snapshot via a default-restricted cold boot.
        harness
            .manager
            .create_computer(ComputerSpec {
                id: Some("warm-seed".into()),
                network: ComputerNetworkSpec {
                    mode: "tap".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
        harness.await_state("warm-seed", ComputerState::Ready).await;
        assert!(!harness.last_launch("warm-seed").is_restore);

        for (slug, net_spec, expected_net, expected_hv) in &policy_cases()[2..] {
            let id = format!("warm-{slug}");
            harness
                .manager
                .create_computer(ComputerSpec {
                    id: Some(id.clone()),
                    network: net_spec.clone(),
                    ..Default::default()
                })
                .await
                .unwrap();
            harness.await_state(&id, ComputerState::Ready).await;
            let launch = harness.last_launch(&id);
            assert!(launch.is_restore, "{id} must hit warm snapshot");
            assert_eq!(&launch.net_policy, expected_net);
            if backend == Backend::Hv {
                assert_eq!(launch.hv_policy.as_ref(), Some(expected_hv));
            }
            harness.assert_live_policy(&id, expected_net, expected_hv);
            harness.manager.remove_computer(&id, true).await.unwrap();
            harness.settle_cleanups().await;
            harness.assert_cleared(&id);
        }
    }
}

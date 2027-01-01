//! The manager at the host location, over drivers shaped like the host's.
//!
//! The host drivers are built elsewhere (W1's per-sandbox HV process, W5's
//! VZ checkpoint); what this manager depends on is only what they claim.
//! `FakeDriver` narrowed to those claims is that dependency, exactly:
//!
//! - VZ runs its VMs in the daemon — no `Prepare`, nothing to adopt, no
//!   staging area — and checkpoints only while the session is unlocked.
//! - HV spawns one VMM process per sandbox — `Prepare` and `Adopt` — and
//!   reads host paths, so it has no staging area either.
//!
//! Neither runs under the jailer. Firecracker's tests in
//! `manager_over_fakes.rs` are the nested location and are unchanged.

mod support;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arcbox_computer_runtime::testkit::agent::Reply;
use arcbox_computer_runtime::{
    CheckpointGate, ComputerError, ComputerMountSpec, ComputerNetworkSpec, ComputerSpec,
    ComputerState, IdleAction, NodeEnvironment, Placement, RestoreComputerSpec, RunLocation,
    SandboxEgressContext, SandboxEgressPolicy, SandboxNetworkPolicyHook, TemplateWarmRef,
    pause_reason,
};
use arcbox_vm_driver::testkit::FakeDriver;
use arcbox_vm_driver::{DriverCapabilities, VmDriver as _, VmId};
use support::{Fixture, Setup, action, drain_actions};

const BUILD: &str = "25E5207k";

/// VZ: the network, not the VM, runs the datapath, so port forwarding
/// comes from `HostNetwork` and the driver claims none.
fn vz_driver() -> FakeDriver {
    FakeDriver::builder()
        .capabilities(DriverCapabilities {
            vsock: true,
            checkpoint: true,
            balloon: true,
            console: true,
            agent_log: true,
            debug: true,
            ..DriverCapabilities::default()
        })
        .build()
}

fn hv_driver() -> FakeDriver {
    FakeDriver::builder()
        .capabilities(DriverCapabilities {
            vsock: true,
            checkpoint: true,
            adopt: true,
            prepare: true,
            port_forward: true,
            balloon: true,
            debug: true,
            ..DriverCapabilities::default()
        })
        .build()
}

/// The screen lock, as the VZ composer's gate reports it.
#[derive(Default)]
struct SessionLock(AtomicBool);

impl CheckpointGate for SessionLock {
    fn checkpoint_available(&self) -> Result<(), String> {
        if self.0.load(Ordering::SeqCst) {
            Err("the session is locked; VZ cannot save a checkpoint until it is unlocked".into())
        } else {
            Ok(())
        }
    }
}

/// Pause, resume, data plane, and a checkpoint restored into a clone: the
/// whole lifecycle over one host driver.
async fn full_cycle(fixture: &Fixture) {
    fixture.agent().on(&["/bin/hello"], Reply::stdout(b"hi"));
    let id = fixture.ready("host").await;
    assert_eq!(fixture.run(&id, &["/bin/hello"]).await, b"hi");
    // Ports are published through forwarding; there is no DNAT ingress.
    assert!(matches!(
        fixture.manager.computer_network_identity(&id),
        Err(ComputerError::FailedPrecondition(_))
    ));

    fixture.manager.pause_computer(&id).await.unwrap();
    fixture.await_state(&id, ComputerState::Paused).await;
    fixture.settle_network_cleanups().await;
    // No ptp_kvm on the host: the push is the guest's only clock source,
    // so it lands before a resume or restore returns.
    let syncs = fixture.agent().clock_syncs();
    fixture
        .manager
        .resume_computer(&id, pause_reason::RESUME)
        .await
        .unwrap();
    fixture.await_state(&id, ComputerState::Ready).await;
    assert!(
        fixture.agent().clock_syncs() > syncs,
        "resume pushed the clock"
    );
    assert_eq!(fixture.run(&id, &["/bin/hello"]).await, b"hi");

    let checkpoint = fixture
        .manager
        .checkpoint_computer(&id, "user".into(), HashMap::new())
        .await
        .unwrap();
    let (clone, _) = fixture
        .manager
        .restore_computer(RestoreComputerSpec {
            id: Some("clone".into()),
            snapshot_id: checkpoint.snapshot_id,
            network_override: true,
            ..RestoreComputerSpec::default()
        })
        .await
        .unwrap();
    fixture.await_state(&clone, ComputerState::Ready).await;
    assert!(
        fixture.agent().clock_syncs() > syncs + 1,
        "restore pushed the clock"
    );
    assert!(
        fixture
            .driver()
            .restored_vms()
            .contains(&VmId::new(&clone).unwrap()),
        "the clone came from the checkpoint"
    );
    assert_eq!(fixture.run(&clone, &["/bin/hello"]).await, b"hi");

    for id in [&id, &clone] {
        fixture.manager.remove_computer(id, false).await.unwrap();
        fixture.await_gone(id).await;
    }
}

/// VZ: no `Prepare`, no `Staging`, no jailer. The VMM starts at boot, the
/// VM is handed host paths, and a copied rootfs still leaves the VM's own
/// area and comes back across a pause.
#[tokio::test]
async fn a_vz_shaped_driver_runs_the_whole_lifecycle() {
    let fixture = Setup::host(
        vz_driver(),
        Placement::host(BUILD).with_network_port_forward(),
    )
    .build()
    .await;
    let capabilities = fixture.manager.capabilities();
    assert_eq!(capabilities.location, RunLocation::Host);
    assert!(capabilities.pause_resume);
    assert_eq!(capabilities.pause_unavailable, None);
    assert!(!capabilities.warm_prespawn, "nothing to spawn ahead");
    assert!(capabilities.port_publishing, "through the network");
    full_cycle(&fixture).await;
}

/// HV: `Prepare` and `Adopt`, no `Staging`, no jailer.
#[tokio::test]
async fn an_hv_shaped_driver_runs_the_whole_lifecycle() {
    let fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .build()
        .await;
    let capabilities = fixture.manager.capabilities();
    assert!(capabilities.pause_resume);
    assert!(
        capabilities.warm_prespawn,
        "a VMM process can be spawned ahead"
    );
    full_cycle(&fixture).await;
}

/// A host VM that outlives the daemon is adopted by the next one, the way
/// an HV sandbox's VMM process outlives it.
#[tokio::test]
async fn an_hv_sandbox_is_adopted_across_a_daemon_restart() {
    let mut fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .build()
        .await;
    fixture.agent().on(&["/bin/hello"], Reply::stdout(b"hi"));
    let id = fixture.ready("survivor").await;

    fixture.manager.detach_all().await.unwrap();
    fixture = fixture.restart().await;
    fixture.await_state(&id, ComputerState::Ready).await;
    assert_eq!(fixture.run(&id, &["/bin/hello"]).await, b"hi");

    // Its disk is reachable through the adopted handle alone.
    fixture.manager.pause_computer(&id).await.unwrap();
    fixture.await_state(&id, ComputerState::Paused).await;
}

/// While the session is locked a VZ pause is refused before anything is
/// frozen, and `GetCapabilities` says so; once unlocked it runs.
#[tokio::test]
async fn a_vz_pause_is_refused_while_the_session_is_locked() {
    let lock = Arc::new(SessionLock::default());
    let fixture = Setup::host(
        vz_driver(),
        Placement::host(BUILD).with_checkpoint_gate(lock.clone()),
    )
    .build()
    .await;
    let id = fixture.ready("locked").await;
    let mut events = fixture.manager.subscribe_events();

    lock.0.store(true, Ordering::SeqCst);
    let unavailable = fixture.manager.capabilities().pause_unavailable;
    assert!(
        unavailable.as_deref().is_some_and(|r| r.contains("locked")),
        "{unavailable:?}"
    );
    match fixture.manager.pause_computer(&id).await {
        Err(ComputerError::FailedPrecondition(reason)) => assert!(reason.contains("locked")),
        other => panic!("expected FAILED_PRECONDITION, got {other:?}"),
    }
    // A user checkpoint is a VZ save too.
    assert!(matches!(
        fixture
            .manager
            .checkpoint_computer(&id, "user".into(), HashMap::new())
            .await,
        Err(ComputerError::FailedPrecondition(_))
    ));
    assert_eq!(
        fixture.manager.inspect_computer(&id).unwrap().state,
        ComputerState::Ready
    );
    assert!(
        !drain_actions(&mut events, &id).contains(&action::PAUSING.to_owned()),
        "a refused pause never starts"
    );

    lock.0.store(false, Ordering::SeqCst);
    assert_eq!(fixture.manager.capabilities().pause_unavailable, None);
    fixture.manager.pause_computer(&id).await.unwrap();
    fixture.await_state(&id, ComputerState::Paused).await;
}

/// The idle detector is held to the same rule: nothing schedules a VZ save
/// while the Mac is locked (ADR 0011, decision 6). The computer stays up.
#[tokio::test(start_paused = true)]
async fn an_idle_vz_pause_does_not_save_while_the_session_is_locked() {
    let lock = Arc::new(SessionLock(AtomicBool::new(true)));
    let fixture = Setup::host(
        vz_driver(),
        Placement::host(BUILD).with_checkpoint_gate(lock),
    )
    .build()
    .await;
    let id = fixture
        .booted(ComputerSpec {
            id: Some("idler".into()),
            idle_timeout_seconds: 2,
            on_idle: IdleAction::Pause,
            ..ComputerSpec::default()
        })
        .await;

    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    fixture.await_state(&id, ComputerState::Ready).await;
    assert!(
        fixture.manager.list_checkpoints(None).unwrap().is_empty()
            && fixture.snapshot_catalog().list(&id).unwrap().is_empty(),
        "no checkpoint was written"
    );
}

/// D3: a sandbox with bind mounts cannot pause.
#[tokio::test]
async fn a_sandbox_with_bind_mounts_cannot_pause() {
    let fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .build()
        .await;
    let id = fixture
        .booted(ComputerSpec {
            id: Some("mounted".into()),
            mounts: vec![ComputerMountSpec {
                source: "/Users/me/src".into(),
                target: "/src".into(),
                readonly: false,
            }],
            ..ComputerSpec::default()
        })
        .await;
    match fixture.manager.pause_computer(&id).await {
        Err(ComputerError::FailedPrecondition(reason)) => {
            assert!(reason.contains("bind mounts"), "{reason}");
        }
        other => panic!("expected FAILED_PRECONDITION, got {other:?}"),
    }
    assert_eq!(
        fixture.manager.inspect_computer(&id).unwrap().state,
        ComputerState::Ready
    );
}

/// D6: a pause from another macOS build does not resume. The sandbox stays
/// paused with its disk, the reason names both builds, and back on the
/// build that wrote it the same resume succeeds.
#[tokio::test]
async fn a_resume_after_a_macos_update_keeps_the_disk_and_says_why() {
    let mut fixture = Setup::host(vz_driver(), Placement::host(BUILD))
        .build()
        .await;
    fixture.agent().on(&["/bin/hello"], Reply::stdout(b"hi"));
    let id = fixture.ready("updated").await;
    fixture.manager.pause_computer(&id).await.unwrap();
    fixture.await_state(&id, ComputerState::Paused).await;
    let parked = fixture.vm_dir(&id).join("paused-rootfs.ext4");
    assert!(parked.exists());

    fixture = fixture.restart_at(Placement::host("25F71")).await;
    fixture.settle_network_cleanups().await;
    match fixture
        .manager
        .resume_computer(&id, pause_reason::RESUME)
        .await
    {
        Err(ComputerError::FailedPrecondition(reason)) => {
            assert!(
                reason.contains(BUILD) && reason.contains("25F71"),
                "{reason}"
            );
        }
        other => panic!("expected FAILED_PRECONDITION, got {other:?}"),
    }
    assert_eq!(
        fixture.manager.inspect_computer(&id).unwrap().state,
        ComputerState::Paused
    );
    assert!(parked.exists(), "the disk is kept");
    assert!(
        fixture.driver().restored_vms().is_empty(),
        "nothing was attempted"
    );

    fixture = fixture.restart_at(Placement::host(BUILD)).await;
    fixture.settle_network_cleanups().await;
    fixture
        .manager
        .resume_computer(&id, pause_reason::RESUME)
        .await
        .unwrap();
    fixture.await_state(&id, ComputerState::Ready).await;
    assert_eq!(fixture.run(&id, &["/bin/hello"]).await, b"hi");
}

/// The nested location keeps its contract: the driver it is given is
/// Firecracker's shape, and without the jailer nothing pauses.
#[tokio::test]
async fn the_nested_location_reports_what_it_always_did() {
    let jailed = Fixture::jailed().await;
    let capabilities = jailed.manager.capabilities();
    assert_eq!(capabilities.location, RunLocation::Nested);
    assert!(capabilities.pause_resume && capabilities.warm_prespawn);
    assert!(capabilities.port_publishing && !capabilities.bind_mounts);

    let direct = Fixture::direct().await;
    assert!(!direct.manager.capabilities().pause_resume);
    assert_eq!(
        direct.driver().capabilities(),
        FakeDriver::new().capabilities()
    );
}

/// Warm create runs on the host without a jailer: the host drivers read
/// host paths, so their checkpoints restore into a fresh VM. The second
/// create of a shape restores the snapshot the first one published.
#[tokio::test]
async fn an_hv_warm_create_restores_the_published_snapshot() {
    let fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .warm()
        .build()
        .await;
    fixture.ready("first").await;
    assert_eq!(fixture.driver().restored_vms(), Vec::<VmId>::new());
    let second = fixture.ready("second").await;
    assert_eq!(
        fixture.driver().restored_vms(),
        vec![VmId::new(&second).unwrap()],
        "the second create of the same shape restores instead of booting"
    );
}

/// A catalog template's pre-warmed snapshot serves a host create: neither
/// host driver stages, so its checkpoints restore into a fresh VM without
/// the jailer the nested location needs.
#[tokio::test]
async fn an_hv_template_create_restores_the_templates_snapshot() {
    let fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .build()
        .await;
    let shape = ComputerSpec {
        vcpus: 1,
        memory_mib: 256,
        ..ComputerSpec::default()
    };
    let source = fixture
        .booted(ComputerSpec {
            id: Some("source".into()),
            ..shape.clone()
        })
        .await;
    fixture.await_state(&source, ComputerState::Ready).await;
    let checkpoint = fixture
        .manager
        .checkpoint_computer(&source, "template".into(), HashMap::new())
        .await
        .unwrap();
    let id = fixture
        .booted(ComputerSpec {
            id: Some("from-template".into()),
            template_warm: Some(TemplateWarmRef {
                snapshot_id: checkpoint.snapshot_id,
                vcpus: 1,
                memory_mib: 256,
            }),
            ..shape
        })
        .await;
    assert_eq!(
        fixture.driver().restored_vms(),
        vec![VmId::new(&id).unwrap()],
        "the template create restored the snapshot instead of booting"
    );
}

/// Restoring from a checkpoint reseeds guest entropy synchronously and fails
/// the restore immediately (instead of reaching READY) if `vm-agent` returns a
/// non-zero exit code or if the 44B `MSG_CLOCK_SYNC` RPC fails (`V-08`).
#[tokio::test]
async fn restore_reseeds_entropy_and_fails_closed_when_entropy_sync_fails() {
    let fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .build()
        .await;
    let source = fixture.ready("entropy-src").await;
    let checkpoint = fixture
        .manager
        .checkpoint_computer(&source, "snap".into(), HashMap::new())
        .await
        .unwrap();

    let restore_spec = |id: &str| arcbox_computer_runtime::sandbox::RestoreComputerSpec {
        id: Some(id.into()),
        snapshot_id: checkpoint.snapshot_id.clone(),
        labels: HashMap::new(),
        network_override: false,
        ttl_seconds: 0,
    };

    // Normal restore succeeds and performs a 44B entropy reseed.
    let (ok_id, _) = fixture
        .manager
        .restore_computer(restore_spec("clone-ok"))
        .await
        .unwrap();
    fixture.await_state(&ok_id, ComputerState::Ready).await;
    assert_eq!(fixture.agent().entropy_reseeds(), 1);

    // Non-zero MSG_EXIT from vm-agent fails the restore instead of marking READY.
    fixture.agent().set_entropy_sync_exit(1);
    let err = fixture
        .manager
        .restore_computer(restore_spec("clone-bad-exit"))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("entropy reseed"),
        "expected entropy reseed rejection error, got: {err}"
    );
    assert!(
        fixture
            .manager
            .inspect_computer(&"clone-bad-exit".into())
            .is_err(),
        "failed restore must unwind reservation rather than leaving a READY sandbox"
    );

    // Transport failure during entropy sync also fails the restore immediately.
    fixture.agent().fail_entropy_sync("broken pipe");
    assert!(
        fixture
            .manager
            .restore_computer(restore_spec("clone-transport-err"))
            .await
            .is_err()
    );
    assert!(
        fixture
            .manager
            .inspect_computer(&"clone-transport-err".into())
            .is_err()
    );
}

/// Writing a new file with `mode == 0` defaults to `0o644`, while overwriting
/// an existing executable file with `mode == 0` preserves its `0o755` `st_mode` (`V-09`).
#[tokio::test]
async fn streaming_write_preserves_existing_mode_when_mode_is_zero() {
    let fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .build()
        .await;
    let id = fixture.ready("files-mode").await;

    fixture
        .manager
        .write_computer_file(&id, "/app/new.txt", 0, b"v1")
        .await
        .unwrap();
    assert_eq!(
        fixture
            .manager
            .stat_computer_path(&id, "/app/new.txt")
            .await
            .unwrap()
            .mode,
        0o644
    );

    fixture
        .manager
        .write_computer_file(&id, "/app/run.sh", 0o755, b"#!/bin/sh\necho 1\n")
        .await
        .unwrap();
    fixture
        .manager
        .write_computer_file(&id, "/app/run.sh", 0, b"#!/bin/sh\necho 2\n")
        .await
        .unwrap();
    let stat = fixture
        .manager
        .stat_computer_path(&id, "/app/run.sh")
        .await
        .unwrap();
    assert_eq!(stat.mode, 0o755);
    assert_eq!(
        fixture
            .manager
            .read_computer_file(&id, "/app/run.sh")
            .await
            .unwrap(),
        b"#!/bin/sh\necho 2\n"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HookCall {
    Prepare {
        id: String,
        has_lease: bool,
        policy: SandboxEgressPolicy,
    },
    Apply {
        id: String,
        has_lease: bool,
        has_nic: bool,
        policy: SandboxEgressPolicy,
    },
    Remove {
        id: String,
    },
}

#[derive(Default)]
struct RecordingEgressHook {
    calls: std::sync::Mutex<Vec<HookCall>>,
    fail_apply: AtomicBool,
}

#[async_trait::async_trait]
impl SandboxNetworkPolicyHook for RecordingEgressHook {
    async fn prepare_egress_policy(
        &self,
        sandbox_id: &str,
        lease: Option<&arcbox_vm_driver::net::NetworkLease>,
        policy: &SandboxEgressPolicy,
    ) -> arcbox_computer_runtime::Result<()> {
        self.calls.lock().unwrap().push(HookCall::Prepare {
            id: sandbox_id.to_owned(),
            has_lease: lease.is_some(),
            policy: policy.clone(),
        });
        Ok(())
    }

    async fn apply_egress_policy(
        &self,
        ctx: &SandboxEgressContext,
    ) -> arcbox_computer_runtime::Result<()> {
        if self.fail_apply.load(Ordering::SeqCst) {
            return Err(ComputerError::Config("simulated egress hook error".into()));
        }
        self.calls.lock().unwrap().push(HookCall::Apply {
            id: ctx.sandbox_id.clone(),
            has_lease: ctx.lease.is_some(),
            has_nic: ctx.nic.is_some(),
            policy: ctx.policy.clone(),
        });
        Ok(())
    }

    async fn remove_egress_policy(&self, sandbox_id: &str) -> arcbox_computer_runtime::Result<()> {
        self.calls.lock().unwrap().push(HookCall::Remove {
            id: sandbox_id.to_owned(),
        });
        Ok(())
    }
}

#[tokio::test]
async fn egress_hook_enforces_policy_across_boot_pause_resume_restore_and_rollback() {
    let hook = Arc::new(RecordingEgressHook::default());
    let fixture = Setup::host(
        hv_driver(),
        Placement::host(BUILD).with_egress_hook(Arc::clone(&hook) as _),
    )
    .build()
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let mut tmp_cfg = arcbox_computer_runtime::RuntimeConfig::default();
    tmp_cfg.firecracker.data_dir = tmp.path().to_string_lossy().into_owned();
    let env_cfg = arcbox_computer_runtime::testkit::fake_environment(&tmp_cfg)
        .unwrap()
        .with_egress_hook(Arc::clone(&hook) as _);
    assert!(env_cfg.egress_hook.is_some());
    let _: NodeEnvironment = env_cfg.environment;

    let ports = std::collections::BTreeSet::from([8080, 11434]);
    let expected_policy = SandboxEgressPolicy::Restricted {
        allow_host: false,
        allow_host_ports: ports.clone(),
        allow_local_network: true,
    };
    let (id, _) = fixture
        .manager
        .create_computer(ComputerSpec {
            id: Some("egress-a".into()),
            network: ComputerNetworkSpec {
                mode: "tap".into(),
                allow_host_ports: ports,
                allow_host: false,
                allow_local_network: true,
            },
            ..Default::default()
        })
        .await
        .unwrap();
    fixture.await_state(&id, ComputerState::Ready).await;

    fixture.manager.pause_computer(&id).await.unwrap();
    fixture.await_state(&id, ComputerState::Paused).await;
    fixture.settle_network_cleanups().await;
    fixture
        .manager
        .resume_computer(&id, pause_reason::RESUME)
        .await
        .unwrap();
    fixture.await_state(&id, ComputerState::Ready).await;

    let snap = fixture
        .manager
        .checkpoint_computer(&id, "egress-snap".into(), HashMap::new())
        .await
        .unwrap();
    let (clone_id, _) = fixture
        .manager
        .restore_computer(RestoreComputerSpec {
            id: Some("egress-clone".into()),
            snapshot_id: snap.snapshot_id.clone(),
            network_override: true,
            ..Default::default()
        })
        .await
        .unwrap();
    // On host placement (VZ/HV), restoring a networked checkpoint with
    // `network_override: false` still preserves the checkpoint's NIC so the
    // driver never rejects a NIC count mismatch (`abctl sandbox restore`).
    let (preserved_id, preserved_ip) = fixture
        .manager
        .restore_computer(RestoreComputerSpec {
            id: Some("egress-preserved".into()),
            snapshot_id: snap.snapshot_id,
            network_override: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_ne!(preserved_ip, "");

    fixture.manager.remove_computer(&id, true).await.unwrap();
    fixture
        .manager
        .remove_computer(&clone_id, true)
        .await
        .unwrap();
    fixture
        .manager
        .remove_computer(&preserved_id, true)
        .await
        .unwrap();

    hook.fail_apply.store(true, Ordering::SeqCst);
    assert!(
        fixture
            .manager
            .create_computer(ComputerSpec {
                id: Some("egress-fail".into()),
                ..Default::default()
            })
            .await
            .is_err()
    );
    assert!(
        fixture
            .manager
            .inspect_computer(&"egress-fail".into())
            .is_err()
    );

    let calls = hook.calls.lock().unwrap().clone();
    // Boot + Resume on egress-a, Restore on egress-clone and egress-preserved (both inherit policy).
    assert!(calls.contains(&HookCall::Prepare {
        id: "egress-a".into(),
        has_lease: true,
        policy: expected_policy.clone(),
    }));
    assert_eq!(
        calls
            .iter()
            .filter(|c| **c
                == HookCall::Apply {
                    id: "egress-a".into(),
                    has_lease: true,
                    has_nic: true,
                    policy: expected_policy.clone(),
                })
            .count(),
        2,
        "boot and resume must both apply egress-a's policy: {calls:?}"
    );
    assert!(calls.contains(&HookCall::Apply {
        id: "egress-clone".into(),
        has_lease: true,
        has_nic: true,
        policy: expected_policy.clone(),
    }));
    assert!(calls.contains(&HookCall::Apply {
        id: "egress-preserved".into(),
        has_lease: true,
        has_nic: true,
        policy: expected_policy,
    }));
    assert!(calls.contains(&HookCall::Remove {
        id: "egress-fail".into()
    }));
}

/// Host sandbox restores match the checkpoint's networking even when the
/// caller omits `network_override` (`abctl sandbox restore`) and even after
/// the origin sandbox record has been removed; `--network none` checkpoints
/// stay networkless with zero NICs.
#[tokio::test]
async fn host_restore_matches_checkpoint_network_mode_without_override() {
    let fixture = Setup::host(hv_driver(), Placement::host(BUILD))
        .build()
        .await;

    // 1. Networked checkpoint restored after removing origin record.
    let net_src = fixture.ready("net-src").await;
    let net_snap = fixture
        .manager
        .checkpoint_computer(&net_src, "net-snap".into(), HashMap::new())
        .await
        .unwrap();
    fixture
        .manager
        .remove_computer(&net_src, true)
        .await
        .unwrap();
    let (_net_clone, net_ip) = fixture
        .manager
        .restore_computer(RestoreComputerSpec {
            id: Some("net-clone".into()),
            snapshot_id: net_snap.snapshot_id,
            network_override: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        !net_ip.is_empty(),
        "networked host checkpoint must allocate a fresh NIC on restore without network_override"
    );

    // 2. Networkless checkpoint stays networkless without network_override.
    let none_src = "none-src".to_owned();
    fixture
        .manager
        .create_computer(ComputerSpec {
            id: Some(none_src.clone()),
            network: ComputerNetworkSpec {
                mode: "none".into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    fixture.await_state(&none_src, ComputerState::Ready).await;
    let none_snap = fixture
        .manager
        .checkpoint_computer(&none_src, "none-snap".into(), HashMap::new())
        .await
        .unwrap();
    let (_none_clone, none_ip) = fixture
        .manager
        .restore_computer(RestoreComputerSpec {
            id: Some("none-clone".into()),
            snapshot_id: none_snap.snapshot_id,
            network_override: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        none_ip.is_empty(),
        "--network none host checkpoint must restore with zero NICs"
    );
}

struct SocketBoundHvDriver(FakeDriver);

struct SocketBoundPrepared {
    inner: Box<dyn arcbox_vm_driver::PreparedVm>,
    socket: std::path::PathBuf,
}

#[async_trait::async_trait]
impl arcbox_vm_driver::PreparedVm for SocketBoundPrepared {
    fn id(&self) -> &VmId {
        self.inner.id()
    }

    fn record(&self) -> arcbox_vm_driver::VmRecord {
        self.inner.record()
    }

    fn alive(&self) -> bool {
        self.inner.alive()
    }

    async fn boot(
        &self,
        spec: arcbox_vm_driver::VmSpec,
    ) -> arcbox_vm_driver::Result<Box<dyn arcbox_vm_driver::VmHandle>> {
        self.inner.boot(spec).await
    }

    async fn restore(
        &self,
        image: &arcbox_vm_driver::CheckpointImage,
        spec: arcbox_vm_driver::RestoreSpec,
    ) -> arcbox_vm_driver::Result<Box<dyn arcbox_vm_driver::VmHandle>> {
        if !self.socket.exists() {
            return Err(arcbox_vm_driver::Error::Driver {
                driver: "hv",
                message: format!("connect {}", self.socket.display()),
                source: Some(Box::new(std::io::Error::from(std::io::ErrorKind::NotFound))),
            });
        }
        self.inner.restore(image, spec).await
    }

    async fn discard(&self) -> arcbox_vm_driver::Result<arcbox_vm_driver::ExitStatus> {
        self.inner.discard().await
    }
}

#[async_trait::async_trait]
impl arcbox_vm_driver::Prepare for SocketBoundHvDriver {
    async fn prepare(
        &self,
        id: &VmId,
        isolation: &arcbox_vm_driver::IsolationSpec,
        runtime_dir: &std::path::Path,
    ) -> arcbox_vm_driver::Result<Box<dyn arcbox_vm_driver::PreparedVm>> {
        std::fs::create_dir_all(runtime_dir)?;
        let socket = runtime_dir.join("vmm.sock");
        std::fs::write(&socket, b"live")?;
        std::fs::write(runtime_dir.join("vmm.log"), b"log")?;
        let inner = self
            .0
            .prepare()
            .unwrap()
            .prepare(id, isolation, runtime_dir)
            .await?;
        Ok(Box::new(SocketBoundPrepared { inner, socket }))
    }
}

#[async_trait::async_trait]
impl arcbox_vm_driver::VmDriver for SocketBoundHvDriver {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn capabilities(&self) -> DriverCapabilities {
        self.0.capabilities()
    }

    async fn boot(
        &self,
        spec: arcbox_vm_driver::VmSpec,
        runtime_dir: &std::path::Path,
    ) -> arcbox_vm_driver::Result<Box<dyn arcbox_vm_driver::VmHandle>> {
        self.0.boot(spec, runtime_dir).await
    }

    async fn restore(
        &self,
        image: &arcbox_vm_driver::CheckpointImage,
        spec: arcbox_vm_driver::RestoreSpec,
        runtime_dir: &std::path::Path,
    ) -> arcbox_vm_driver::Result<Box<dyn arcbox_vm_driver::VmHandle>> {
        self.0.restore(image, spec, runtime_dir).await
    }

    fn adopt(&self) -> Option<&dyn arcbox_vm_driver::Adopt> {
        self.0.adopt()
    }

    fn prepare(&self) -> Option<&dyn arcbox_vm_driver::Prepare> {
        Some(self)
    }
}

async fn await_pool_slot(
    sandboxes_dir: &std::path::Path,
    exclude: Option<&str>,
) -> (String, std::path::PathBuf) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Ok(entries) = std::fs::read_dir(sandboxes_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("pool-") || exclude == Some(name.as_str()) {
                    continue;
                }
                let path = entry.path();
                let staged_ok =
                    std::fs::metadata(path.join("staged/rootfs.ext4")).is_ok_and(|m| m.len() == 6);
                if path.join("vmm.sock").exists() && staged_ok {
                    // Allow the background `pool.offer` right after staging to publish.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    return (name, path);
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "warm pool slot did not appear under {}",
            sandboxes_dir.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// End-to-end HV warm-pool regression test: claiming a pre-warmed slot with a
/// live `vmm.sock` preserves the socket across restore, `remove_computer`
/// cleans up the adopted `sandboxes/pool-*` dir, and a broken slot whose
/// `vmm.sock` is missing transparently falls back to a fresh cold prepare.
#[tokio::test]
async fn hv_warm_pool_preserves_socket_cleans_on_remove_and_falls_back_when_stale() {
    let dir = tempfile::Builder::new()
        .prefix("abx")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::write(dir.path().join("k"), b"kernel").unwrap();
    std::fs::write(dir.path().join("r.ext4"), b"rootfs").unwrap();

    let mut config = arcbox_computer_runtime::RuntimeConfig::default();
    config.firecracker.data_dir = dir.path().to_string_lossy().into_owned();
    config.firecracker.dmsetup_candidates = Some(Vec::new());
    config.firecracker.pool_size = 1;
    config.defaults.kernel = dir.path().join("k").to_string_lossy().into_owned();
    config.defaults.rootfs = dir.path().join("r.ext4").to_string_lossy().into_owned();

    let inner_driver = hv_driver();
    let agent = arcbox_computer_runtime::testkit::agent::FakeAgentFactory::new();
    let mut env = arcbox_computer_runtime::testkit::fake_environment(&config).unwrap();
    env.driver = Arc::new(SocketBoundHvDriver(inner_driver.clone()));
    env.agent = Arc::new(agent);
    let manager =
        arcbox_computer_runtime::ComputerManager::new_at(config, env, Placement::host(BUILD))
            .unwrap()
            .into_shared();

    let mut events = manager.subscribe_events();
    let (origin, _) = manager
        .create_computer(ComputerSpec {
            id: Some("origin".into()),
            ..ComputerSpec::default()
        })
        .await
        .unwrap();
    support::await_action(&mut events, &origin, action::READY).await;
    let snap = manager
        .checkpoint_computer(&origin, "pool-snap".into(), HashMap::new())
        .await
        .unwrap();

    // First restore populates the warm pool in the background.
    let (c1, _) = manager
        .restore_computer(RestoreComputerSpec {
            id: Some("clone-1".into()),
            snapshot_id: snap.snapshot_id.clone(),
            network_override: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        manager.inspect_computer(&c1).unwrap().state,
        ComputerState::Ready
    );

    let sandboxes_dir = dir.path().join("sandboxes");
    let (pool_1, pool_1_dir) = await_pool_slot(&sandboxes_dir, None).await;

    // Second restore claims `pool_1`, preserving its live `vmm.sock`.
    let (c2, _) = manager
        .restore_computer(RestoreComputerSpec {
            id: Some("clone-2".into()),
            snapshot_id: snap.snapshot_id.clone(),
            network_override: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        manager.inspect_computer(&c2).unwrap().state,
        ComputerState::Ready
    );
    assert!(
        inner_driver
            .restored_vms()
            .contains(&VmId::new(&pool_1).unwrap()),
        "clone-2 must have claimed pre-warmed slot {pool_1}"
    );
    assert!(pool_1_dir.join("vmm.sock").exists());
    assert!(!pool_1_dir.join("state.json").exists());

    // Removing `clone-2` cleans both `sandboxes/clone-2` and `sandboxes/pool_1`.
    manager.remove_computer(&c2, false).await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while manager.inspect_computer(&c2).is_ok() {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!sandboxes_dir.join("clone-2").exists());
    assert!(
        !pool_1_dir.exists(),
        "adopted pool slot dir {pool_1} must be removed on rm"
    );

    // Wait for the refill slot, break its `vmm.sock`, and verify cold fallback.
    let (_pool_2, pool_2_dir) = await_pool_slot(&sandboxes_dir, Some(&pool_1)).await;
    std::fs::remove_file(pool_2_dir.join("vmm.sock")).unwrap();

    let (c3, _) = manager
        .restore_computer(RestoreComputerSpec {
            id: Some("clone-3".into()),
            snapshot_id: snap.snapshot_id,
            network_override: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        manager.inspect_computer(&c3).unwrap().state,
        ComputerState::Ready
    );
    assert!(
        inner_driver
            .restored_vms()
            .contains(&VmId::new("clone-3").unwrap()),
        "broken pool slot must fall back cleanly to cold prepare under clone-3"
    );
    assert!(
        !pool_2_dir.exists(),
        "broken pool slot dir must be cleaned up during fallback"
    );
    manager.shutdown().await;
}

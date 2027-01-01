//! The restore flow's sub-task: bringing a checkpointed computer back up.
//!
//! Moved here from `sandbox::checkpoint` by R3 PR-F1c, unchanged: this is the
//! body `Effect::SpawnRestore` names — claim a pre-warmed slot or prepare and
//! stage a fresh one, load the image, re-address the guest, journal what it
//! now owns. Everything around it stays with the manager: the durable intent,
//! the id reservation, the atomic `ReadyWithOutcome` commit, and the rollback
//! that unwinds a failure. `sandbox::checkpoint::restore_from_snapshot` is
//! still the caller until R3 PR-F2 flips the manager onto the actor.
//!
//! Two orderings inside are load-bearing and commented at their sites: the
//! clock sync stays **detached** (awaiting it measured +57 ms on the restore
//! hot path, CORE-80), and the claimed slot's journal is cleared only *after*
//! the adopting computer's own journal is durable — the other order leaves a
//! crash window with no journal at all, and the slot-keyed VMM, chroot and
//! CoW invisible to reconciliation.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arcbox_vm_driver::net::{GuestNetwork, NetworkIdentity, NetworkLease};
use arcbox_vm_driver::{
    CheckpointImage, IsolationSpec, NicSpec, PreparedVm, VmDriver, VmHandle, VmId,
};
use tracing::warn;

use super::clock::{self, ClockPush};
use crate::agent::{GuestAgent, GuestAgentFactory};
use crate::config::RuntimeConfig;
use crate::error::{ComputerError, Result};
use crate::lifecycle::runtime::ComputerRuntime;
use crate::sandbox;
use crate::sandbox::boot::{StageError, stage_rootfs_cow_or_copy};
use crate::sandbox::pool::PreparedSlot;
use crate::sandbox::reconcile::JournaledLease;
use crate::sandbox::spec::restore_spec;
use crate::snapshot::SnapshotMeta;
use crate::snapshot_cow::{CowHandle, CowManager};

/// What the restore sub-task needs that its computer already has.
pub struct RestoreVm<'a> {
    /// The id being restored *into* — not the checkpoint's own.
    pub new_id: &'a str,
    pub snap_meta: &'a SnapshotMeta,
    pub lease: Option<&'a NetworkLease>,
    /// The interface activating that lease produced, if any.
    pub nic: Option<NicSpec>,
    /// The addressing the snapshot baked, read from the snapshot rather than
    /// from a constant: every journal this restore writes and the TAP it
    /// attaches to must agree with it.
    pub net_invariant: bool,
    pub vm_dir: &'a Path,
    /// How the restored VMM is confined (`IsolationSpec::None` on a host
    /// driver).
    pub isolation: &'a IsolationSpec,
    /// The reserved instance: a claimed pool slot is recorded on it before
    /// anything else, because failure cleanup and the startup sweep key the
    /// chroot and dm/CoW teardown on that id.
    pub instance: &'a Arc<Mutex<ComputerRuntime>>,
    /// A pre-warmed slot this restore adopted (CORE-78), when the pool had
    /// one for this checkpoint.
    pub claimed: Option<PreparedSlot>,
    pub config: &'a RuntimeConfig,
    pub cow_manager: &'a CowManager,
    pub driver: &'a Arc<dyn VmDriver>,
    pub network: &'a dyn GuestNetwork,
    pub agents: &'a dyn GuestAgentFactory,
    /// Whether the guest clock push is awaited.
    pub clock: ClockPush,
}

/// A restored VM, with everything the computer must now own.
pub struct RestoredVm {
    pub prepared: Arc<dyn PreparedVm>,
    pub handle: Arc<dyn VmHandle>,
    pub agent: Arc<dyn GuestAgent>,
    /// What the guest holds on its interface, read under the mode its
    /// snapshot was addressed in.
    pub identity: Option<NetworkIdentity>,
    pub cow_handle: Option<CowHandle>,
    /// Whether a pre-warmed slot served this restore.
    pub pool_hit: bool,
    pub timings: RestoreTimings,
}

/// Phase clocks for the completion log: restore latency is a product metric
/// (CORE-75) and the breakdown is what makes a regression attributable. A
/// pool hit pre-executed the spawn and staging phases, so those two collapse
/// and the log reports them honestly as ~0 rather than faking them.
pub struct RestoreTimings {
    pub prepared: Instant,
    pub staged: Instant,
    pub loaded: Instant,
    pub guest_cfg: Instant,
}

/// A restore that failed before its commit, carrying whatever it had already
/// acquired so the caller can unwind it (`rollback_restore`).
pub struct RestoreFailure {
    pub error: ComputerError,
    pub prepared: Option<Arc<dyn PreparedVm>>,
    pub cow_handle: Option<CowHandle>,
}

/// Restore the VM: claim or prepare, stage, load, configure the guest, and
/// journal what the computer now owns.
///
/// Every failure returns [`RestoreFailure`] rather than unwinding here: a
/// pre-commit restore failure is rolled back by force-removing the whole
/// reservation, which is the caller's transaction to end.
#[allow(
    clippy::result_large_err,
    reason = "the failure hands back the half-built sandbox's resources; boxing it is a refactor of its own"
)]
pub async fn restore_vm(inputs: RestoreVm<'_>) -> std::result::Result<RestoredVm, RestoreFailure> {
    let RestoreVm {
        new_id,
        snap_meta,
        lease,
        nic,
        net_invariant,
        vm_dir,
        isolation,
        instance,
        claimed,
        config,
        cow_manager,
        driver,
        network,
        agents,
        clock: _clock,
    } = inputs;

    // CORE-78: a pre-warmed slot has already executed the spawn and
    // staging blocks below; claiming one leaves LoadSnapshot + guest
    // reconfiguration as the only restore work. From the claim on, the
    // slot's resources are owned by this restore and unwind through
    // rollback_restore like freshly created ones.
    let mut pool_hit = claimed.is_some();
    let mut claimed_slot_dir: Option<PathBuf> = None;
    // The id this restore's resources are keyed by (the slot's for a pool
    // hit), which is also the id the driver prepared the VMM under.
    let (prepared, resource_owner, rootfs, staged_checkpoint, pending_cow, t_prepared, t_staged) =
        if let Some(slot) = claimed {
            // Record the adopting sandbox's slot id first: failure cleanup
            // and crash reconciliation key the chroot and dm/CoW teardown
            // on it (see release_runtime_resources / sweep_orphans).
            instance.lock().unwrap().pool_slot_id = Some(slot.slot_id.clone());
            let handover = sandbox::reconcile::ComputerStateRecord::new(
                new_id,
                sandbox::journaled_pid(&*slot.prepared),
                lease
                    .as_ref()
                    .map(|lease| JournaledLease::from_snapshot(lease, net_invariant)),
                slot.cow_handle.as_ref(),
                config,
                None,
            )
            .map(|record| {
                record
                    .with_vmm(sandbox::journaled_vmm(&*slot.prepared))
                    .with_pool_slot(Some(&slot.slot_id))
            })
            .and_then(|record| sandbox::reconcile::write_state_record(vm_dir, &record));
            let PreparedSlot {
                slot_id,
                prepared: slot_prepared,
                cow_handle,
                rootfs,
                image,
                vm_dir: slot_vm_dir,
            } = slot;
            match handover {
                Ok(()) => {
                    // Only now is the slot's own journal superseded: the
                    // adopted record is durable under the sandbox id. The
                    // crash window where both journals exist is safe — the
                    // startup sweep is idempotent over already-released
                    // resources. Clearing BEFORE the adopted write is
                    // confirmed would open the opposite window: a crash
                    // with NEITHER journal, leaving the slot-keyed FC,
                    // chroot, and CoW invisible to reconciliation.
                    // Use non-recursive `remove_dir` rather than `remove_dir_all`:
                    // jailed Firecracker slot dirs are empty once `state.json` is
                    // cleared and are removed here, whereas HV keeps its live
                    // `vmm.sock`, `vmm.log`, and host-staged disk in `slot_vm_dir`
                    // for the VM's entire lifetime (cleaned up on release).
                    if let Err(error) = sandbox::reconcile::clear_state_record(&slot_vm_dir) {
                        warn!(
                            sandbox_id = %new_id,
                            slot_id = %slot_id,
                            error = %error,
                            "claimed slot journal not cleared; the startup sweep will reconcile it"
                        );
                    } else if let Err(error) = tokio::fs::remove_dir(&slot_vm_dir).await
                        && !matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                        )
                    {
                        warn!(
                            sandbox_id = %new_id,
                            slot_id = %slot_id,
                            error = %error,
                            "claimed slot runtime dir not removed"
                        );
                    }
                }
                Err(error) => {
                    // Keep the slot journal: it is the only durable record
                    // of the slot-keyed resources if this rollback gets
                    // interrupted.
                    return Err(RestoreFailure {
                        error,
                        prepared: Some(slot_prepared),
                        cow_handle,
                    });
                }
            }
            // Both phases were pre-executed by the slot; the timestamps
            // collapse so the completion log reports them honestly as ~0.
            let t_claimed = std::time::Instant::now();
            claimed_slot_dir = Some(slot_vm_dir);
            (
                slot_prepared,
                slot_id,
                rootfs,
                image,
                cow_handle,
                t_claimed,
                t_claimed,
            )
        } else {
            let cold = prepare_and_stage_cold(
                new_id,
                snap_meta,
                lease,
                net_invariant,
                vm_dir,
                isolation,
                config,
                cow_manager,
                driver,
            )
            .await?;
            (
                cold.prepared,
                new_id.to_owned(),
                cold.rootfs,
                cold.staged_checkpoint,
                cold.cow_handle,
                cold.t_prepared,
                cold.t_staged,
            )
        };

    // What the guest holds on its interface once this restore has
    // configured it, read under the mode its snapshot was addressed in.
    // Derived once — the agent and the re-address RPC must not disagree.
    let identity = lease
        .as_ref()
        .map(|lease| network.identity(lease, sandbox::attach_mode(snap_meta.net_invariant)));
    // An invariant guest already holds it, so its agent can be told
    // straight away. A legacy one still carries its origin's address
    // until the RPC below lands, and this host cannot name that — so
    // nothing is told how to reach it by address in the meantime.
    let settled_on_load = snap_meta.net_invariant.then(|| identity.clone()).flatten();

    let (mut prepared, mut pending_cow, mut t_prepared, mut t_staged) =
        (prepared, pending_cow, t_prepared, t_staged);

    // Load the image on the prepared VMM: the disk is the rootfs staging
    // put in the VMM's reach, eth0 lands on the fresh TAP. If a claimed
    // warm-pool slot fails before commit with a stale-slot or transport error
    // (e.g. dead VMM or missing control socket), discard it cleanly and fall
    // back once to a fresh cold prepare + restore.
    let restore = match restore_spec(&resource_owner, rootfs, nic.clone(), isolation.clone()) {
        Ok(spec) => spec,
        Err(error) => {
            return Err(RestoreFailure {
                error,
                prepared: Some(prepared),
                cow_handle: pending_cow,
            });
        }
    };
    let handle: Arc<dyn VmHandle> = match prepared.restore(&staged_checkpoint, restore).await {
        Ok(handle) => Arc::from(handle),
        Err(error)
            if claimed_slot_dir.is_some()
                && is_stale_slot_restore_error(prepared.alive(), &error) =>
        {
            let broken_dir = claimed_slot_dir.take().expect("checked is_some above");
            warn!(
                sandbox_id = %new_id,
                slot_id = %resource_owner,
                error = %error,
                "claimed restore pool slot failed before commit; discarding broken slot and falling back to cold prepare"
            );
            discard_broken_slot(
                new_id,
                vm_dir,
                &resource_owner,
                &broken_dir,
                prepared,
                pending_cow.take(),
                instance,
                lease,
                net_invariant,
                config,
                cow_manager,
            )
            .await?;

            pool_hit = false;
            let cold = prepare_and_stage_cold(
                new_id,
                snap_meta,
                lease,
                net_invariant,
                vm_dir,
                isolation,
                config,
                cow_manager,
                driver,
            )
            .await?;
            prepared = cold.prepared;
            pending_cow = cold.cow_handle;
            t_prepared = cold.t_prepared;
            t_staged = cold.t_staged;
            let cold_restore =
                match restore_spec(new_id, cold.rootfs, nic.clone(), isolation.clone()) {
                    Ok(spec) => spec,
                    Err(error) => {
                        return Err(RestoreFailure {
                            error,
                            prepared: Some(prepared),
                            cow_handle: pending_cow,
                        });
                    }
                };
            match prepared
                .restore(&cold.staged_checkpoint, cold_restore)
                .await
            {
                Ok(handle) => Arc::from(handle),
                Err(error) => {
                    return Err(RestoreFailure {
                        error: error.into(),
                        prepared: Some(prepared),
                        cow_handle: pending_cow,
                    });
                }
            }
        }
        Err(error) => {
            return Err(RestoreFailure {
                error: error.into(),
                prepared: Some(prepared),
                cow_handle: pending_cow,
            });
        }
    };
    let agent = match agents.connect(Arc::clone(&handle), settled_on_load.as_ref()) {
        Ok(agent) => agent,
        Err(error) => {
            return Err(RestoreFailure {
                error,
                prepared: Some(prepared),
                cow_handle: pending_cow,
            });
        }
    };

    let t_loaded = std::time::Instant::now();

    // On snapshot restore, synchronise the frozen guest wall clock AND inject
    // 32 bytes of fresh host CSPRNG entropy synchronously before marking READY
    // (V-08). A failure or non-zero agent exit aborts the restore immediately
    // so cloned sandboxes never execute workloads with identical CRNG state.
    if let Err(error) = clock::push_restore_entropy(new_id, &agent, "restore").await {
        return Err(RestoreFailure {
            error,
            prepared: Some(Arc::clone(&prepared)),
            cow_handle: pending_cow,
        });
    }

    // Re-address the guest to the fresh allocation. The restored kernel
    // still carries the origin's `ip=` boot configuration, so without
    // this the clone would squat the origin's IP on its new TAP and
    // never own the address its DNAT/expose mappings target. Unlike the
    // clock, a fresh-network restore without a working network is the
    // silent breakage `network_override` exists to prevent — fail the
    // restore rather than hand back a half-networked sandbox.
    let net_reconfig = async {
        // Invariant-addressed snapshot: the guest already holds the fixed
        // link-local identity and its resolv.conf already points at the
        // fixed gateway; the fresh TAP carries the new pool IP host-side.
        // Zero guest-side work (CORE-81). Legacy snapshots (flag absent /
        // false) keep the reconfig RPC below.
        if snap_meta.net_invariant {
            return Ok(());
        }
        let Some(identity) = identity.as_ref() else {
            return Ok(());
        };
        let cmd = crate::boot_proto::NetReconfigCommand {
            ip: sandbox::ipv4(identity.ip)?,
            netmask: sandbox::netmask(identity.prefix_len),
            gateway: sandbox::ipv4(identity.gateway)?,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            agent.reconfigure_network(&cmd),
        )
        .await
        .map_err(|_| ComputerError::Vsock("net reconfig after restore timed out".into()))
        .and_then(|r| r)
    };

    // The reconfig RPC is the only guest configuration still awaited —
    // and only by legacy snapshots; invariant snapshots return
    // immediately above. A legacy guest holds the pool address only
    // once it returns, so that is where its agent learns the identity.
    let configured = net_reconfig.await.and_then(|()| {
        if snap_meta.net_invariant {
            Ok(Arc::clone(&agent))
        } else {
            agents.connect(Arc::clone(&handle), identity.as_ref())
        }
    });
    let agent = match configured {
        Ok(agent) => agent,
        Err(error) => {
            return Err(RestoreFailure {
                error,
                prepared: Some(Arc::clone(&prepared)),
                cow_handle: pending_cow,
            });
        }
    };

    let t_guest_cfg = std::time::Instant::now();

    // Persist cleanup metadata before handing runtime resources to the
    // instance. A failed durable write aborts and unwinds every resource.
    let adopted_slot = instance.lock().unwrap().pool_slot_id.clone();
    let final_journal = sandbox::reconcile::ComputerStateRecord::new(
        new_id,
        sandbox::journaled_pid(&*prepared),
        lease
            .as_ref()
            .map(|lease| JournaledLease::from_snapshot(lease, net_invariant)),
        pending_cow.as_ref(),
        config,
        None,
    )
    .map(|record| {
        record
            .with_vmm(sandbox::journaled_vmm(&*prepared))
            .with_pool_slot(adopted_slot.as_deref())
    })
    .and_then(|record| sandbox::reconcile::write_state_record(vm_dir, &record));
    if let Err(error) = final_journal {
        return Err(RestoreFailure {
            error,
            prepared: Some(Arc::clone(&prepared)),
            cow_handle: pending_cow,
        });
    }

    Ok(RestoredVm {
        prepared,
        handle,
        agent,
        identity,
        cow_handle: pending_cow,
        pool_hit,
        timings: RestoreTimings {
            prepared: t_prepared,
            staged: t_staged,
            loaded: t_loaded,
            guest_cfg: t_guest_cfg,
        },
    })
}

struct ColdStagedRestore {
    prepared: Arc<dyn PreparedVm>,
    rootfs: PathBuf,
    staged_checkpoint: CheckpointImage,
    cow_handle: Option<CowHandle>,
    t_prepared: Instant,
    t_staged: Instant,
}

#[allow(
    clippy::too_many_arguments,
    clippy::result_large_err,
    reason = "cold prepare + staging shares the restore task's inputs and failure handoff"
)]
async fn prepare_and_stage_cold(
    new_id: &str,
    snap_meta: &SnapshotMeta,
    lease: Option<&NetworkLease>,
    net_invariant: bool,
    vm_dir: &Path,
    isolation: &IsolationSpec,
    config: &RuntimeConfig,
    cow_manager: &CowManager,
    driver: &Arc<dyn VmDriver>,
) -> std::result::Result<ColdStagedRestore, RestoreFailure> {
    let mut pending_cow: Option<CowHandle> = None;
    let spawned: Result<Arc<dyn PreparedVm>> = async {
        let prepared =
            sandbox::vmm::prepare_vm(driver, &VmId::new(new_id)?, isolation, vm_dir).await?;
        Ok(Arc::from(prepared))
    }
    .await;
    let spawned_prepared = match spawned {
        Ok(spawned) => spawned,
        Err(error) => {
            return Err(RestoreFailure {
                error,
                prepared: None,
                cow_handle: None,
            });
        }
    };

    let pid = sandbox::journaled_pid(&*spawned_prepared);
    let vmm = sandbox::journaled_vmm(&*spawned_prepared);
    let journal = |cow: Option<&CowHandle>| {
        sandbox::reconcile::ComputerStateRecord::new(
            new_id,
            pid,
            lease.map(|lease| JournaledLease::from_snapshot(lease, net_invariant)),
            cow,
            config,
            None,
        )
        .map(|record| record.with_vmm(vmm.clone()))
        .and_then(|record| sandbox::reconcile::write_state_record(vm_dir, &record))
    };
    if let Err(error) = journal(None) {
        return Err(RestoreFailure {
            error,
            prepared: Some(Arc::clone(&spawned_prepared)),
            cow_handle: None,
        });
    }

    let t_prepared = Instant::now();
    let setup_result: Result<(PathBuf, CheckpointImage)> =
        async {
            let record = spawned_prepared.record();
            let staging = sandbox::vmm::staging_of(spawned_prepared.staging(), &record);
            if let Some(k) = snap_meta.kernel_path.as_deref() {
                staging.stage_kernel(Path::new(k)).await?;
            }
            let rootfs = snap_meta.rootfs_path.as_deref().ok_or_else(|| {
                ComputerError::Snapshot(format!(
                    "checkpoint {} records no rootfs template; there is no disk to restore \
                 it onto",
                    snap_meta.id
                ))
            })?;
            let staged =
                match stage_rootfs_cow_or_copy(cow_manager, &*staging, new_id, rootfs, &journal)
                    .await
                {
                    Ok(staged) => staged,
                    Err(StageError { error, cow_handle }) => {
                        pending_cow = cow_handle;
                        return Err(error);
                    }
                };
            pending_cow = staged.cow_handle;
            let image = staging
                .stage_checkpoint(&sandbox::catalogued_checkpoint(snap_meta)?)
                .await?;
            Ok((staged.path, image))
        }
        .await;

    let (rootfs, staged_checkpoint) = match setup_result {
        Ok(staged) => staged,
        Err(error) => {
            return Err(RestoreFailure {
                error,
                prepared: Some(Arc::clone(&spawned_prepared)),
                cow_handle: pending_cow,
            });
        }
    };
    Ok(ColdStagedRestore {
        prepared: spawned_prepared,
        rootfs,
        staged_checkpoint,
        cow_handle: pending_cow,
        t_prepared,
        t_staged: Instant::now(),
    })
}

/// Discards a claimed pool slot whose `PreparedVm::restore` failed before
/// commit so the restore can retry cleanly on a fresh cold `driver.prepare()`.
#[allow(
    clippy::too_many_arguments,
    clippy::result_large_err,
    reason = "tears down every resource the failed slot handover acquired before cold fallback"
)]
async fn discard_broken_slot(
    new_id: &str,
    vm_dir: &Path,
    slot_id: &str,
    slot_vm_dir: &Path,
    slot_prepared: Arc<dyn PreparedVm>,
    slot_cow: Option<CowHandle>,
    instance: &Arc<Mutex<ComputerRuntime>>,
    lease: Option<&NetworkLease>,
    net_invariant: bool,
    config: &RuntimeConfig,
    cow_manager: &CowManager,
) -> std::result::Result<(), RestoreFailure> {
    let record_runtime_dir = slot_prepared.record().runtime_dir;
    // Kill and reap the broken slot's VMM first: dm-snapshot teardown
    // returns EBUSY while a VMM still holds the block device open.
    if let Err(error) = slot_prepared.discard().await {
        return Err(RestoreFailure {
            error: ComputerError::Process(format!(
                "discard broken pool slot {slot_id} for sandbox {new_id}: {error}"
            )),
            prepared: Some(slot_prepared),
            cow_handle: slot_cow,
        });
    }
    if let Some(cow_handle) = slot_cow
        && let Err(error) = cow_manager.teardown_checked(&cow_handle).await
    {
        return Err(RestoreFailure {
            error: error.into(),
            prepared: None,
            cow_handle: Some(cow_handle),
        });
    }

    let sandboxes_dir = PathBuf::from(&config.firecracker.data_dir).join("sandboxes");
    for dir in [slot_vm_dir, record_runtime_dir.as_path()] {
        if let Err(error) =
            super::release::remove_managed_pool_dir(dir, vm_dir, &sandboxes_dir).await
        {
            warn!(
                sandbox_id = %new_id,
                slot_id = %slot_id,
                path = %dir.display(),
                %error,
                "broken pool slot runtime dir not removed before cold fallback"
            );
        }
    }

    // The broken slot's VMM, CoW overlay, and runtime dir are gone; clear
    // its ownership from the runtime and crash journal before cold prepare
    // allocates fresh resources under `new_id`.
    instance.lock().unwrap().pool_slot_id = None;
    let cleared_journal = sandbox::reconcile::ComputerStateRecord::new(
        new_id,
        None,
        lease.map(|lease| JournaledLease::from_snapshot(lease, net_invariant)),
        None,
        config,
        None,
    )
    .and_then(|record| sandbox::reconcile::write_state_record(vm_dir, &record));
    if let Err(error) = cleared_journal {
        return Err(RestoreFailure {
            error,
            prepared: None,
            cow_handle: None,
        });
    }
    Ok(())
}

/// Whether a `PreparedVm::restore` failure on a claimed pre-warmed slot
/// indicates the slot itself is dead or unreachable (exited VMM, missing
/// control socket, broken transport) rather than a bad spec or checkpoint
/// that a fresh cold prepare would hit identically.
fn is_stale_slot_restore_error(slot_alive: bool, error: &arcbox_vm_driver::Error) -> bool {
    match error {
        arcbox_vm_driver::Error::InvalidSpec(_)
        | arcbox_vm_driver::Error::ForeignCheckpoint(_)
        | arcbox_vm_driver::Error::Network(_)
        | arcbox_vm_driver::Error::PreconditionFailed(_) => false,
        arcbox_vm_driver::Error::WrongState {
            state: arcbox_vm_driver::VmState::Exited(_),
            ..
        } => true,
        arcbox_vm_driver::Error::Io(io) => is_transport_io_error(io),
        arcbox_vm_driver::Error::Driver { source, .. } => {
            !slot_alive
                || source
                    .as_deref()
                    .is_some_and(|err| error_chain_has_transport_io(err))
        }
        _ => !slot_alive,
    }
}

fn is_transport_io_error(io: &std::io::Error) -> bool {
    matches!(
        io.kind(),
        std::io::ErrorKind::NotFound
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::NotConnected
    )
}

fn error_chain_has_transport_io(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = current {
        if let Some(io) = e.downcast_ref::<std::io::Error>()
            && is_transport_io_error(io)
        {
            return true;
        }
        current = e.source();
    }
    false
}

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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use arcbox_vm_driver::testkit::{FakeDriver, FakeNetwork};
    use arcbox_vm_driver::{
        BootSpec, CheckpointFormat, CheckpointOptions, ConsoleSpec, DiskSpec, DriverCapabilities,
        Error as DrvErr, ExitStatus, RestoreSpec, VmRecord, VmSpec, VmState,
    };
    use async_trait::async_trait;
    use chrono::Utc;

    use super::*;
    use crate::lifecycle::tasks::release;
    use crate::sandbox::{ComputerSpec, ROOTFS_DISK_ID};
    use crate::snapshot::{SnapshotCatalog, SnapshotGeometry, SnapshotType};
    use crate::snapshot_cow::{CowOptions, CowTestProbe};
    use crate::testkit::agent::FakeAgentFactory;

    enum GuardMode {
        RequireSocket(PathBuf),
        FailExited,
        FailForeignCheckpoint,
    }

    struct GuardedPrepared {
        inner: Box<dyn PreparedVm>,
        mode: GuardMode,
        discarded: Arc<AtomicBool>,
    }

    #[async_trait]
    impl PreparedVm for GuardedPrepared {
        fn id(&self) -> &VmId {
            self.inner.id()
        }
        fn record(&self) -> VmRecord {
            self.inner.record()
        }
        fn alive(&self) -> bool {
            !matches!(self.mode, GuardMode::FailExited) && self.inner.alive()
        }
        async fn boot(&self, spec: VmSpec) -> arcbox_vm_driver::Result<Box<dyn VmHandle>> {
            self.inner.boot(spec).await
        }
        async fn restore(
            &self,
            image: &CheckpointImage,
            spec: RestoreSpec,
        ) -> arcbox_vm_driver::Result<Box<dyn VmHandle>> {
            match &self.mode {
                GuardMode::RequireSocket(sock) if !sock.exists() => Err(DrvErr::Driver {
                    driver: "hv",
                    message: format!("connect {}", sock.display()),
                    source: Some(Box::new(std::io::Error::from(std::io::ErrorKind::NotFound))),
                }),
                GuardMode::RequireSocket(_) => self.inner.restore(image, spec).await,
                GuardMode::FailExited => Err(DrvErr::WrongState {
                    id: self.inner.id().clone(),
                    state: VmState::Exited(ExitStatus::signaled(9)),
                    expected: "prepared",
                }),
                GuardMode::FailForeignCheckpoint => {
                    Err(DrvErr::ForeignCheckpoint(CheckpointFormat::new("other/1")))
                }
            }
        }
        async fn discard(&self) -> arcbox_vm_driver::Result<ExitStatus> {
            self.discarded.store(true, Ordering::SeqCst);
            self.inner.discard().await
        }
    }

    struct TestEnv {
        dir: tempfile::TempDir,
        driver: FakeDriver,
        config: Arc<RuntimeConfig>,
        snap_meta: SnapshotMeta,
        image: CheckpointImage,
        cow: Arc<CowManager>,
        cow_probe: Option<Arc<CowTestProbe>>,
    }

    impl TestEnv {
        async fn new(with_cow_probe: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let driver = FakeDriver::builder()
                .capabilities(DriverCapabilities {
                    vsock: true,
                    checkpoint: true,
                    adopt: true,
                    prepare: true,
                    ..DriverCapabilities::default()
                })
                .build();
            let mut config = RuntimeConfig::default();
            config.firecracker.data_dir = dir.path().to_string_lossy().into_owned();
            config.firecracker.dmsetup_candidates = Some(Vec::new());
            let config = Arc::new(config);
            let (kernel, rootfs) = (dir.path().join("vmlinux"), dir.path().join("rootfs.ext4"));
            std::fs::write(&kernel, b"kernel").unwrap();
            std::fs::write(&rootfs, b"rootfs").unwrap();
            let (origin_dir, snap_dir) = (
                dir.path().join("sandboxes/origin"),
                dir.path().join("snapshots/snap-1"),
            );
            std::fs::create_dir_all(&origin_dir).unwrap();
            std::fs::create_dir_all(&snap_dir).unwrap();
            let vm = driver
                .boot(
                    VmSpec {
                        id: VmId::new("origin").unwrap(),
                        cpus: 1,
                        memory_mib: 128,
                        boot: BootSpec::Kernel {
                            image: kernel.clone(),
                            cmdline: String::new(),
                            initrd: None,
                        },
                        disks: vec![DiskSpec {
                            id: ROOTFS_DISK_ID.to_owned(),
                            path: rootfs.clone(),
                            read_only: false,
                            root: true,
                            cache: Default::default(),
                        }],
                        nics: vec![],
                        vsock: None,
                        shares: vec![],
                        console: ConsoleSpec::Off,
                        balloon: false,
                        entropy: false,
                        dirty_tracking: false,
                        isolation: IsolationSpec::None,
                        rosetta: false,
                        nested_virt: false,
                        debug_console: None,
                    },
                    &origin_dir,
                )
                .await
                .unwrap();
            let image = vm
                .checkpoint()
                .unwrap()
                .checkpoint(&snap_dir, CheckpointOptions::default())
                .await
                .unwrap();
            let snap_meta = SnapshotMeta {
                id: "snap-1".into(),
                vm_id: "origin".into(),
                name: Some("snap".into()),
                labels: HashMap::new(),
                snapshot_type: SnapshotType::Full,
                vmstate_path: snap_dir.join("vmstate"),
                mem_path: Some(snap_dir.join("mem")),
                created_at: Utc::now(),
                parent_id: None,
                kernel_path: Some(kernel.to_string_lossy().into_owned()),
                rootfs_path: Some(rootfs.to_string_lossy().into_owned()),
                net_invariant: true,
                geometry: Some(SnapshotGeometry {
                    vcpus: 1,
                    memory_mib: 128,
                }),
                format: image.format.as_str().to_owned(),
            };
            let cow_probe = with_cow_probe.then(|| Arc::new(CowTestProbe::default()));
            let opts = CowOptions::new(&config.firecracker.data_dir);
            let cow = Arc::new(match &cow_probe {
                Some(p) => CowManager::new_with_test_probe(opts, Arc::clone(p)).unwrap(),
                None => CowManager::new(opts).unwrap(),
            });
            Self {
                dir,
                driver,
                config,
                snap_meta,
                image,
                cow,
                cow_probe,
            }
        }

        async fn slot(
            &self,
            slot_id: &str,
            mode: GuardMode,
            cow_handle: Option<CowHandle>,
            hv_files: bool,
        ) -> (PreparedSlot, PathBuf, Arc<AtomicBool>) {
            let slot_vm_dir = self.dir.path().join("sandboxes").join(slot_id);
            std::fs::create_dir_all(&slot_vm_dir).unwrap();
            let rec = sandbox::reconcile::ComputerStateRecord::new(
                slot_id,
                None,
                None,
                None,
                &self.config,
                None,
            )
            .unwrap();
            sandbox::reconcile::write_state_record(&slot_vm_dir, &rec).unwrap();
            let rootfs = if hv_files {
                std::fs::create_dir_all(slot_vm_dir.join("staged")).unwrap();
                for (f, b) in [
                    ("vmm.sock", b"live".as_slice()),
                    ("vmm.log", b"log"),
                    ("staged/rootfs.ext4", b"rootfs"),
                ] {
                    std::fs::write(slot_vm_dir.join(f), b).unwrap();
                }
                slot_vm_dir.join("staged/rootfs.ext4")
            } else {
                self.dir.path().join("rootfs.ext4")
            };
            let inner = self
                .driver
                .prepare()
                .unwrap()
                .prepare(
                    &VmId::new(slot_id).unwrap(),
                    &IsolationSpec::None,
                    &slot_vm_dir,
                )
                .await
                .unwrap();
            let discarded = Arc::new(AtomicBool::new(false));
            let slot = PreparedSlot {
                slot_id: slot_id.to_owned(),
                prepared: Arc::new(GuardedPrepared {
                    inner,
                    mode,
                    discarded: Arc::clone(&discarded),
                }),
                cow_handle,
                rootfs,
                image: self.image.clone(),
                vm_dir: slot_vm_dir.clone(),
            };
            (slot, slot_vm_dir, discarded)
        }

        async fn run(
            &self,
            new_id: &str,
            claimed: Option<PreparedSlot>,
        ) -> (
            std::result::Result<RestoredVm, RestoreFailure>,
            Arc<Mutex<ComputerRuntime>>,
            PathBuf,
        ) {
            let vm_dir = self.dir.path().join("sandboxes").join(new_id);
            std::fs::create_dir_all(&vm_dir).unwrap();
            let instance = Arc::new(Mutex::new(ComputerRuntime::new(
                new_id.to_owned(),
                ComputerSpec::default(),
                None,
                vm_dir.clone(),
            )));
            let driver: Arc<dyn VmDriver> = Arc::new(self.driver.clone());
            let (network, agents) = (FakeNetwork::new(), FakeAgentFactory::new());
            let res = restore_vm(RestoreVm {
                new_id,
                snap_meta: &self.snap_meta,
                lease: None,
                nic: None,
                net_invariant: true,
                vm_dir: &vm_dir,
                isolation: &IsolationSpec::None,
                instance: &instance,
                claimed,
                config: &self.config,
                cow_manager: &self.cow,
                driver: &driver,
                network: &network,
                agents: &agents,
                clock: ClockPush::Awaited,
            })
            .await;
            (res, instance, vm_dir)
        }
    }

    #[tokio::test]
    async fn claimed_slot_preserves_live_vmm_sock_cleans_on_release_and_removes_empty_dir() {
        let env = TestEnv::new(false).await;
        let sock = env.dir.path().join("sandboxes/pool-hvlive01/vmm.sock");
        let mode = GuardMode::RequireSocket(sock.clone());
        let (slot, slot_vm_dir, _) = env.slot("pool-hvlive01", mode, None, true).await;
        let (res, instance, vm_dir) = env.run("clone-hv", Some(slot)).await;
        let restored = res.unwrap_or_else(|f| panic!("pool hit must succeed: {}", f.error));
        assert!(restored.pool_hit && !slot_vm_dir.join("state.json").exists());
        assert!(sock.exists() && slot_vm_dir.join("vmm.log").exists());

        {
            let mut inst = instance.lock().unwrap();
            inst.prepared = Some(restored.prepared);
            inst.handle = Some(restored.handle);
        }
        let net: Arc<dyn GuestNetwork> = Arc::new(FakeNetwork::new());
        let snaps = Arc::new(SnapshotCatalog::new(&env.config.firecracker.data_dir));
        release::release_everything("clone-hv", &instance, &net, &env.config, &env.cow, &snaps)
            .await
            .unwrap();
        assert!(!vm_dir.exists() && !slot_vm_dir.exists());

        let mode = GuardMode::RequireSocket(env.dir.path().join("rootfs.ext4"));
        let (empty_slot, empty_dir, _) = env.slot("pool-fcempty1", mode, None, false).await;
        let (res, _, _) = env.run("clone-fc", Some(empty_slot)).await;
        let restored = res.unwrap_or_else(|f| panic!("empty slot must succeed: {}", f.error));
        assert!(restored.pool_hit && !empty_dir.exists());
    }

    #[tokio::test]
    async fn stale_claimed_slot_discards_broken_slot_and_falls_back_to_cold_prepare() {
        for (case, slot_id, new_id, use_exited) in [
            ("missing_socket", "pool-stale001", "clone-fb-sock", false),
            ("exited_vmm", "pool-stale002", "clone-fb-dead", true),
        ] {
            let env = TestEnv::new(true).await;
            let root = env.dir.path();
            let slot_cow = CowHandle {
                dm_name: format!("arcbox-cow-{slot_id}"),
                dm_device: format!("/dev/mapper/arcbox-cow-{slot_id}"),
                cow_loop: "/dev/loop0".into(),
                cow_file: root.join(format!("cow/arcbox-cow-{slot_id}.img")),
                template_path: root.join("rootfs.ext4"),
            };
            let mode = if use_exited {
                GuardMode::FailExited
            } else {
                GuardMode::RequireSocket(root.join(format!("sandboxes/{slot_id}/missing.sock")))
            };
            let (slot, slot_vm_dir, discarded) =
                env.slot(slot_id, mode, Some(slot_cow), true).await;
            let (res, instance, vm_dir) = env.run(new_id, Some(slot)).await;
            let restored = res.unwrap_or_else(|f| panic!("{case}: {}", f.error));
            let probe = env.cow_probe.as_ref().unwrap();
            assert!(!restored.pool_hit && discarded.load(Ordering::SeqCst));
            assert_eq!((probe.teardown_count(), probe.setup_count()), (1, 1));
            assert!(!slot_vm_dir.exists() && instance.lock().unwrap().pool_slot_id.is_none());
            assert_eq!(restored.handle.id().as_str(), new_id);
            let journal: serde_json::Value =
                serde_json::from_slice(&std::fs::read(vm_dir.join("state.json")).unwrap()).unwrap();
            assert_eq!(journal["pool_slot_id"], serde_json::Value::Null);
        }
    }

    #[tokio::test]
    async fn non_stale_slot_error_does_not_trigger_cold_fallback() {
        let env = TestEnv::new(false).await;
        let mode = GuardMode::FailForeignCheckpoint;
        let (slot, _, discarded) = env.slot("pool-nofb0001", mode, None, true).await;
        let (res, _, _) = env.run("clone-nofb", Some(slot)).await;
        let err = res.err().expect("foreign checkpoint must fail").error;
        assert!(matches!(
            err,
            ComputerError::Driver(DrvErr::ForeignCheckpoint(_))
        ));
        assert!(!discarded.load(Ordering::SeqCst));
        assert_eq!(env.driver.restored_vms(), Vec::<VmId>::new());

        let drv = |msg: &str, src| DrvErr::Driver {
            driver: "hv",
            message: msg.into(),
            source: src,
        };
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        for (alive, err, expected) in [
            (true, DrvErr::InvalidSpec("bad".into()), false),
            (true, drv("corrupt", None), false),
            (false, drv("crashed", None), true),
            (true, drv("connect", Some(Box::new(refused))), true),
        ] {
            assert_eq!(is_stale_slot_restore_error(alive, &err), expected, "{err}");
        }
    }
}

//! The lifecycle actor: sole owner of the statig machine.
//!
//! One actor task per [`super::VmLifecycleManager`]. Commands arrive on an
//! `mpsc` channel, boot/stop sub-tasks report completions on a second channel,
//! and the public state is published through a `watch` channel — so read paths
//! never contend with a boot in flight, and `ForceStop` preempts by aborting
//! the in-flight sub-task instead of racing a lock (the role the old
//! `transition_lock` bypass played).
//!
//! The actor never blocks: slow I/O (machine create/start, agent probing,
//! graceful stop) runs in spawned sub-tasks (see `boot.rs`) whose completions
//! come back as [`InternalEvent`]s. Every dispatch drains the machine's
//! [`Effect`]s and executes them here.

mod storage;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use statig::blocking::IntoStateMachineExt;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{EngineError, Result};
use crate::event::{Event, EventBus};
use crate::machine::MachineManager;
use arcbox_image::boot_assets::BootAssetProvider;

use super::balloon;
use super::balloon::controller::{
    BalloonCommand, BalloonController, BalloonDeps, PressureWatch, WatchFrame,
};
use super::machine::{Effect, Effects, Notify, State, VmEvent, VmLifecycle};
use super::{
    BALLOON_SHRINK_DELAY_SECS, HealthMonitor, RecoveryPolicy, VmLifecycleConfig, VmLifecycleState,
};

/// A command sent from the facade to the lifecycle actor.
pub(super) enum Command {
    CheckStorage {
        reservation: crate::machine::StorageMaintenance,
        reply: oneshot::Sender<Result<()>>,
    },
    StopStorage {
        reservation: crate::machine::StorageMaintenance,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Restarts an existing checked pair without releasing its maintenance reservation.
    ResumeStorage {
        reservation: crate::machine::StorageMaintenance,
        cancelled: CancellationToken,
        reply: oneshot::Sender<Result<u32>>,
    },
    /// Ensure the VM is ready; reply with the agent CID.
    EnsureReady {
        /// Startup budget for a boot this command may initiate.
        timeout: Duration,
        /// Resolved with the CID once the agent is ready.
        reply: oneshot::Sender<Result<u32>>,
    },
    /// Gracefully stop the VM; reply when the stop completes.
    Shutdown {
        /// Resolved when the VM reached `Stopped` (or the stop failed).
        reply: oneshot::Sender<Result<()>>,
    },
    /// Stop the VM (if running), apply `reconfigure` inside the actor before
    /// any queued `EnsureReady` boot can start, then boot and reply with CID.
    ReconfigureAndRestart {
        /// Optional startup budget override; `None` computes `startup_timeout()`
        /// after `reconfigure` updates backend/resource settings.
        timeout: Option<Duration>,
        /// Mutates desired backend/resources once the previous VM has stopped.
        reconfigure: Box<dyn FnOnce() -> Result<()> + Send>,
        /// Resolved with the restarted VM's agent CID.
        reply: oneshot::Sender<Result<u32>>,
    },
    /// Force-terminate the VM, preempting any in-flight boot or stop.
    ForceStop {
        /// Resolved once the machine record is removed.
        reply: oneshot::Sender<Result<()>>,
    },
    /// Activity signal (a proxied Docker request, a Kubernetes hold):
    /// exit `Idle` if applicable.
    Activity,
}

/// A completion reported by a boot/stop sub-task.
pub(super) enum InternalEvent {
    /// The boot sub-task finished: the guest agent is ready.
    AgentReady,
    /// The boot sub-task failed terminally (retries exhausted or timeout).
    BootFailed(String),
    /// The stop sub-task finished: the machine stopped.
    Stopped,
    /// The stop sub-task failed.
    StopFailed(String),
    /// The removal sub-task finished successfully.
    Removed,
    /// The removal sub-task failed, including a blocking-task join failure.
    RemoveFailed(String),
}

/// An [`InternalEvent`] tagged with the epoch of the sub-task that sent it.
///
/// `JoinHandle::abort` is best-effort: a sub-task that already completed and
/// enqueued its outcome is unaffected, so after a `ForceStop` + reboot a stale
/// completion from the superseded task can still be sitting in the channel.
/// The actor bumps its epoch on every spawn/abort and drops completions whose
/// epoch doesn't match the live sub-task, so a stale `AgentReady`/`Stopped`
/// can neither clobber the new task's `inflight` handle nor drive the machine.
pub(super) struct Completion {
    /// Epoch of the sub-task that produced this outcome.
    pub(super) epoch: u64,
    /// The outcome itself.
    pub(super) outcome: InternalEvent,
}

/// State shared between the facade, the actor, and boot/stop sub-tasks.
///
/// Everything here is either immutable after construction or atomic, so the
/// facade can serve synchronous reads (`backend()`, `restart_generation()`)
/// without a round-trip through the actor.
pub(super) struct LifecycleShared {
    /// Machine name this lifecycle operates on.
    pub(super) machine_name: String,
    /// Filename of the persistent dockerd data image under `<data_dir>/data/`.
    pub(super) data_image_filename: String,
    /// Data directory.
    pub(super) data_dir: std::path::PathBuf,
    /// Machine manager for VM operations.
    pub(super) machine_manager: Arc<MachineManager>,
    /// Event bus for lifecycle notifications.
    pub(super) event_bus: EventBus,
    /// Boot asset provider.
    pub(super) boot_assets: Arc<BootAssetProvider>,
    /// Recovery policy (retry counter persists across boot attempts).
    pub(super) recovery: RecoveryPolicy,
    /// Health monitor.
    pub(super) health_monitor: Arc<HealthMonitor>,
    /// Configuration.
    pub(super) config: VmLifecycleConfig,
    /// Live hypervisor backend, encoded as `VmBackend as u8`. Seeded from the
    /// persisted machine; updated by `set_backend` for the next (re)boot.
    pub(super) backend: std::sync::atomic::AtomicU8,
    /// vCPUs the next (re)boot creates the machine with. Seeded from
    /// `config.default_vm`; updated by `set_resources`.
    pub(super) desired_cpus: std::sync::atomic::AtomicU32,
    /// Memory in MiB the next (re)boot creates the machine with. Seeded from
    /// `config.default_vm`; updated by `set_resources`.
    pub(super) desired_memory_mb: std::sync::atomic::AtomicU64,
    /// VM incarnation counter, bumped on every stop (see `restart_generation`).
    pub(super) restart_generation: std::sync::atomic::AtomicU64,
    /// Timestamp of last activity (epoch millis, for idle detection).
    pub(super) last_activity_ms: std::sync::atomic::AtomicU64,
    /// Live host-side operations (proxied Docker requests in flight). The
    /// idle gate never fires while this is non-zero — a VM serving a pull
    /// or build is not idle no matter how old the last activity stamp is.
    pub(super) active_ops: std::sync::atomic::AtomicUsize,
    /// Whether Kubernetes holds the VM in the active state. A watch, so
    /// whatever follows the cluster (the LoadBalancer port reconcile) can
    /// wait for it instead of polling.
    pub(super) kubernetes_hold: tokio::sync::watch::Sender<bool>,
}

impl LifecycleShared {
    /// Records activity, updating the last-activity timestamp.
    pub(super) fn record_activity(&self) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.last_activity_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Returns seconds since last activity.
    fn idle_seconds(&self) -> u64 {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        now_ms.saturating_sub(last) / 1000
    }

    /// The VM configuration the next (re)boot creates the machine with:
    /// `config.default_vm` under the live CPU and memory limits.
    pub(super) fn desired_vm(&self) -> super::DefaultVmConfig {
        super::DefaultVmConfig {
            cpus: self.desired_cpus.load(Ordering::Acquire),
            memory_mb: self.desired_memory_mb.load(Ordering::Acquire),
            ..self.config.default_vm.clone()
        }
    }

    /// Returns the System VM's current hypervisor backend.
    pub(super) fn backend(&self) -> arcbox_vmm::VmBackend {
        let encoded = self.backend.load(Ordering::Acquire);
        arcbox_vmm::VmBackend::try_from(encoded).unwrap_or_else(|unknown| {
            unreachable!("only `VmBackend as u8` is stored, never {unknown}")
        })
    }

    /// The backend the System VM boots with on this host: the configured
    /// one, or QEMU on an Apple silicon Mac without hardware virtualization
    /// ([`arcbox_vmm::VmBackend::on_host`]). Never persisted: the machine
    /// record keeps [`Self::backend`].
    pub(super) fn effective_backend(&self) -> arcbox_vmm::VmBackend {
        self.backend()
            .on_host(crate::host_virtualization().available)
    }

    /// `config.startup_timeout`, stretched for the effective backend.
    pub(super) fn startup_timeout(&self) -> std::time::Duration {
        self.config.startup_timeout * self.effective_backend().startup_timeout_factor()
    }

    /// Gets the agent CID for this lifecycle's machine.
    fn get_cid(&self) -> Result<u32> {
        self.machine_manager
            .get_cid(&self.machine_name)
            .ok_or_else(|| EngineError::Machine("default machine has no CID".to_string()))
    }
}

/// Production [`BalloonDeps`]: agent RPCs for guest stats and the pressure
/// watch, the VM manager for balloon targets.
pub(super) struct RealBalloonDeps {
    pub(super) shared: Arc<LifecycleShared>,
}

impl RealBalloonDeps {
    fn connect_agent(&self) -> Result<crate::agent_client::AgentClient> {
        self.shared
            .machine_manager
            .connect_agent(&self.shared.machine_name)
    }
}

impl BalloonDeps for RealBalloonDeps {
    type Watch = AgentPressureWatch;

    /// The host-driven idle descent has no macOS backend to serve:
    /// - VZ (measured 2026-07-29, macOS 26.4): Apple applies neither
    ///   `vm_deallocate` nor any `madvise` to inflated pages — a 15.35 GB
    ///   inflation left the daemon's `phys_footprint` byte-identical, and
    ///   real host pressure *compressed* the pages as live data.
    /// - HV: reclaims, but without a target. The guest's free page
    ///   reporting hands idle ranges to `arcbox-virtio-balloon`, which
    ///   the HV backend releases by refreshing their stage-2 mapping
    ///   (2026-09-25); a host-side shrink would only starve the guest of
    ///   memory it was already giving back. See the `balloon` module docs.
    fn reclaim_capable(&self) -> bool {
        false
    }

    fn full_memory_bytes(&self) -> Option<u64> {
        self.shared
            .machine_manager
            .get(&self.shared.machine_name)
            .map(|info| info.memory_mb * 1024 * 1024)
    }

    fn set_balloon_target(&self, bytes: u64) -> Result<()> {
        let info = self
            .shared
            .machine_manager
            .get(&self.shared.machine_name)
            .ok_or_else(|| EngineError::Machine("machine record missing".to_string()))?;
        self.shared
            .machine_manager
            .vm_manager()
            .set_balloon_target(&info.vm_id, bytes)
    }

    /// Any failure (connect, RPC, timeout) folds to `None`: the policy treats
    /// "unknown" as its own signal — never shrink on it, and fail open while
    /// shrunk, since a reclaim-thrashing guest is exactly one that cannot
    /// answer.
    async fn guest_stats(&self, budget: Duration) -> Option<balloon::GuestStats> {
        let mut agent = self.connect_agent().ok()?;
        let query = async move {
            let info = if agent.is_blocking() {
                tokio::task::spawn_blocking(move || agent.get_system_info_blocking())
                    .await
                    .ok()?
                    .ok()?
            } else {
                agent.get_system_info().await.ok()?
            };
            Some(balloon::GuestStats {
                total: info.total_memory,
                available: info.available_memory,
                loadavg1: info.load_average.first().copied().unwrap_or(0.0),
            })
        };
        tokio::time::timeout(budget, query).await.ok().flatten()
    }

    async fn open_pressure_watch(&self) -> Result<AgentPressureWatch> {
        use super::balloon::controller::{
            PRESSURE_MAX_REFAULT_RATE, PRESSURE_MIN_AVAILABLE, PRESSURE_PSI_FULL_STALL_US,
            WATCH_KEEPALIVE, WATCH_WINDOW,
        };

        let mut agent = self.connect_agent()?;
        agent
            .watch_memory_pressure(arcbox_connect::v1::WatchMemoryPressureRequest {
                timeout_ms: u32::try_from(WATCH_WINDOW.as_millis()).unwrap_or(u32::MAX),
                min_available_bytes: PRESSURE_MIN_AVAILABLE,
                max_refault_rate: PRESSURE_MAX_REFAULT_RATE,
                keepalive_ms: u32::try_from(WATCH_KEEPALIVE.as_millis()).unwrap_or(u32::MAX),
                psi_full_stall_us: PRESSURE_PSI_FULL_STALL_US,
                ..Default::default()
            })
            .await?;
        let mut watch = AgentPressureWatch { agent };
        // The agent acks with an immediate frame; anything else (an error
        // frame from an old agent, silence) means "unsupported" and the
        // controller degrades to stats polling.
        watch.next_frame(Duration::from_secs(5)).await?;
        Ok(watch)
    }
}

/// [`PressureWatch`] over the agent's `WatchMemoryPressure` event stream.
pub(super) struct AgentPressureWatch {
    agent: crate::agent_client::AgentClient,
}

impl PressureWatch for AgentPressureWatch {
    async fn next_frame(&mut self, max_wait: Duration) -> Result<WatchFrame> {
        use arcbox_connect::v1::memory_pressure_event::Reason;

        let event = self.agent.next_memory_pressure_event(max_wait).await?;
        Ok(match event.reason.as_known() {
            Some(Reason::LowAvailable | Reason::RefaultSpike) => WatchFrame::Pressure,
            Some(Reason::Settled) => WatchFrame::Settled,
            Some(Reason::WindowElapsed) => WatchFrame::WindowElapsed,
            // KEEPALIVE, plus any reason newer than this host: the proto
            // pins unknown reasons to decode as KEEPALIVE, so `None` must
            // fold the same way and never read as pressure.
            Some(Reason::Keepalive) | None => WatchFrame::Keepalive,
        })
    }
}

/// A deferred reconfigure hook queued behind an in-flight stop (or boot+stop).
struct PendingReconfigure {
    timeout: Option<Duration>,
    reconfigure: Box<dyn FnOnce() -> Result<()> + Send>,
    reply: oneshot::Sender<Result<u32>>,
}

/// The lifecycle actor: owns the statig machine and executes its effects.
pub(super) struct LifecycleActor {
    storage_start: Option<crate::machine::StorageMaintenance>,
    storage_cancel: Option<CancellationToken>,
    storage_stop: Option<crate::machine::StorageMaintenance>,
    storage_stopping: bool,
    storage_boot_done: Option<JoinHandle<()>>,
    shared: Arc<LifecycleShared>,
    /// Commands from the facade.
    commands: mpsc::UnboundedReceiver<Command>,
    /// Completions from boot/stop sub-tasks.
    events_rx: mpsc::UnboundedReceiver<Completion>,
    /// Cloned into every spawned sub-task so it can report back.
    events_tx: mpsc::UnboundedSender<Completion>,
    /// Publishes the public state after every dispatch.
    state_tx: watch::Sender<VmLifecycleState>,
    /// Effect sink passed to every dispatch as the statig context.
    effects: Effects,
    /// Parked `ensure_ready` callers, resolved on agent-ready or boot failure.
    waiters: Vec<oneshot::Sender<Result<u32>>>,
    /// Parked `shutdown` callers, resolved when the stop completes.
    stop_waiters: Vec<oneshot::Sender<Result<()>>>,
    /// Queued atomic reconfigure hooks to execute strictly before the next boot.
    pending_reconfigures: VecDeque<PendingReconfigure>,
    /// Startup budget for a boot deferred until the current stop finishes.
    pending_timeout: Option<Duration>,
    /// A graceful stop requested while a boot was in flight, dispatched as
    /// soon as the boot resolves (the actor-model equivalent of the old
    /// `transition_lock` making `shutdown` wait for the boot).
    pending_stop: bool,
    /// The in-flight boot, stop, or removal sub-task.
    inflight: Option<JoinHandle<()>>,
    /// Epoch of the live sub-task; bumped on every spawn and abort so stale
    /// completions from superseded tasks are recognized and dropped.
    epoch: u64,
    /// Command sender back into this actor, cloned into the balloon
    /// controller's activity callback so pressure exits ride the state
    /// machine like any other activity.
    cmd_tx: mpsc::UnboundedSender<Command>,
    /// Drives the balloon controller (EnterIdle / ExitIdle).
    balloon_tx: mpsc::UnboundedSender<BalloonCommand>,
    /// Controller receiver, consumed when `run` spawns the controller.
    balloon_seed: Option<mpsc::UnboundedReceiver<BalloonCommand>>,
}

impl LifecycleActor {
    /// Creates the actor half of a lifecycle channel pair.
    pub(super) fn new(
        shared: Arc<LifecycleShared>,
        commands: mpsc::UnboundedReceiver<Command>,
        cmd_tx: mpsc::UnboundedSender<Command>,
        state_tx: watch::Sender<VmLifecycleState>,
    ) -> Self {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (balloon_tx, balloon_rx) = mpsc::unbounded_channel();
        Self {
            storage_start: None,
            storage_cancel: None,
            storage_stop: None,
            storage_stopping: false,
            storage_boot_done: None,
            shared,
            commands,
            events_rx,
            events_tx,
            state_tx,
            effects: Effects::default(),
            waiters: Vec::new(),
            stop_waiters: Vec::new(),
            pending_reconfigures: VecDeque::new(),
            pending_timeout: None,
            pending_stop: false,
            inflight: None,
            epoch: 0,
            cmd_tx,
            balloon_tx,
            balloon_seed: Some(balloon_rx),
        }
    }

    /// Runs the actor until the facade (all command senders) is dropped.
    pub(super) async fn run(mut self) {
        let mut machine = VmLifecycle
            .uninitialized_state_machine()
            .init_with_context(&mut self.effects);

        // The balloon controller lives exactly as long as the actor: its
        // command channel closes when the actor drops `balloon_tx`.
        if let Some(balloon_rx) = self.balloon_seed.take() {
            let deps = RealBalloonDeps {
                shared: Arc::clone(&self.shared),
            };
            let shared = Arc::clone(&self.shared);
            let cmd_tx = self.cmd_tx.clone();
            let activity = Arc::new(move || {
                shared.record_activity();
                let _ = cmd_tx.send(Command::Activity);
            });
            drop(tokio::spawn(
                BalloonController::new(balloon_rx, deps, activity).run(),
            ));
        }

        let mut idle_ticker = tokio::time::interval(Duration::from_secs(BALLOON_SHRINK_DELAY_SECS));
        idle_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        // Poll for a guest-initiated stop (PSCI SYSTEM_RESET) so a guest reboot
        // becomes an in-place VMM reboot. Coarse interval: reboot isn't
        // latency-critical and an idle daemon shouldn't wake often.
        const VM_LIVENESS_POLL_SECS: u64 = 2;
        let mut liveness_ticker = tokio::time::interval(Duration::from_secs(VM_LIVENESS_POLL_SECS));
        liveness_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            // Split-borrow the receivers away from `self` so the dispatch
            // helpers can borrow `self` mutably inside the match arms.
            tokio::select! {
                cmd = self.commands.recv() => {
                    let Some(cmd) = cmd else { break };
                    self.on_command(&mut machine, cmd);
                }
                Some(ev) = self.events_rx.recv() => {
                    self.on_internal(&mut machine, ev);
                }
                _ = idle_ticker.tick() => {
                    self.on_idle_tick(&mut machine);
                }
                _ = liveness_ticker.tick() => {
                    self.on_liveness_tick(&mut machine);
                }
            }
        }

        // Facade dropped: tear down any in-flight sub-task.
        if let Some(handle) = self.inflight.take() {
            handle.abort();
        }
    }

    /// Current public state.
    fn public(&self) -> VmLifecycleState {
        *self.state_tx.borrow()
    }

    /// Dispatches one event to the machine, publishes the new public state,
    /// and executes the effects the transition emitted.
    ///
    /// Synchronous by design: the machine is a pure decision core (its
    /// handlers never await), so dispatch uses statig's blocking engine —
    /// which also sidesteps the rustc higher-ranked `Send` inference
    /// limitation (rust#100013) the async engine runs into.
    fn dispatch(&mut self, machine: &mut Machine, event: VmEvent) {
        let before = machine.state().to_public();
        machine.handle_with_context(&event, &mut self.effects);
        let after = machine.state().to_public();

        if before != after {
            tracing::info!(
                machine = %self.shared.machine_name,
                from = before.as_str(),
                to = after.as_str(),
                "VM lifecycle transition"
            );
            self.state_tx.send_replace(after);

            // Balloon control derives from the Idle transitions themselves,
            // so every path out of idle (activity, stop, reboot, force-stop)
            // restores memory without each transition having to say so.
            if after == VmLifecycleState::Idle {
                let _ = self.balloon_tx.send(BalloonCommand::EnterIdle);
            } else if before == VmLifecycleState::Idle {
                let _ = self.balloon_tx.send(BalloonCommand::ExitIdle);
            }
        }

        for effect in self.effects.take() {
            self.apply(effect);
        }
    }

    /// Executes one effect emitted by a transition.
    fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::SpawnBoot { create, timeout_ms } => {
                let epoch = self.abort_inflight();
                let shared = Arc::clone(&self.shared);
                let events = self.events_tx.clone();
                let timeout = Duration::from_millis(timeout_ms);
                let reservation = self.storage_start.take();
                let cancelled = self.storage_cancel.clone();
                self.inflight = Some(tokio::spawn(async move {
                    if let Some(reservation) = reservation {
                        shared
                            .run_storage_boot(
                                reservation,
                                cancelled.unwrap(),
                                timeout,
                                epoch,
                                &events,
                            )
                            .await;
                    } else {
                        shared.run_boot(create, timeout, epoch, &events).await;
                    }
                }));
            }
            Effect::SpawnStorageStop => self.spawn_storage_stop(),
            Effect::SpawnStop => {
                let epoch = self.abort_inflight();
                let shared = Arc::clone(&self.shared);
                let events = self.events_tx.clone();
                self.inflight = Some(tokio::spawn(async move {
                    shared.run_stop(epoch, &events).await;
                }));
            }
            Effect::SpawnReboot { timeout_ms } => {
                let epoch = self.abort_inflight();
                let shared = Arc::clone(&self.shared);
                let events = self.events_tx.clone();
                let timeout = Duration::from_millis(timeout_ms);
                self.inflight = Some(tokio::spawn(async move {
                    shared.run_reboot(timeout, epoch, &events).await;
                }));
            }
            Effect::AbortInflight => {
                self.abort_inflight();
            }
            Effect::RemoveMachine => {
                // `remove(force = true)` tears the VM down synchronously (a
                // hypervisor stop that can block for seconds); keep it off the
                // actor. Publish completion only after the blocking task joins.
                let epoch = self.epoch;
                let shared = Arc::clone(&self.shared);
                let events = self.events_tx.clone();
                self.inflight = Some(tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        shared
                            .machine_manager
                            .remove_if_present(&shared.machine_name, true)
                    })
                    .await;
                    let outcome = match result {
                        Ok(Ok(_)) => InternalEvent::Removed,
                        Ok(Err(error)) => InternalEvent::RemoveFailed(error.to_string()),
                        Err(error) => InternalEvent::RemoveFailed(format!(
                            "machine removal task failed: {error}"
                        )),
                    };
                    let _ = events.send(Completion { epoch, outcome });
                }));
            }
            Effect::BumpGeneration => {
                self.shared
                    .restart_generation
                    .fetch_add(1, Ordering::Release);
            }
            Effect::Publish(notify) => {
                let name = self.shared.machine_name.clone();
                self.shared.event_bus.publish(match notify {
                    Notify::Started => Event::MachineStarted { name },
                    Notify::Idle => Event::MachineIdle { name },
                    Notify::Stopped => Event::MachineStopped { name },
                });
            }
            Effect::ReadyWaiters => {
                for waiter in self.waiters.drain(..) {
                    let _ = waiter.send(self.shared.get_cid());
                }
            }
            Effect::FailWaiters(reason) => {
                for waiter in self.waiters.drain(..) {
                    let _ = waiter.send(Err(EngineError::Vm(reason.clone())));
                }
            }
        }
    }

    fn on_command(&mut self, machine: &mut Machine, cmd: Command) {
        match cmd {
            Command::CheckStorage { reservation, reply } => {
                self.on_storage_check(reservation, reply);
            }
            Command::StopStorage { reservation, reply } => {
                self.on_storage_stop(machine, reservation, reply);
            }
            Command::ResumeStorage {
                reservation,
                cancelled,
                reply,
            } => {
                if !reservation.belongs_to(&self.shared.machine_manager)
                    || cancelled.is_cancelled()
                    || !self.public().needs_start()
                    || self.inflight.is_some()
                {
                    let _ = reply.send(Err(EngineError::invalid_state(
                        "storage recovery requires its stopped System VM",
                    )));
                    return;
                }
                self.storage_start = Some(reservation);
                self.storage_cancel = Some(cancelled);
                self.waiters.push(reply);
                self.dispatch(
                    machine,
                    VmEvent::Start {
                        create: false,
                        timeout_ms: self.shared.startup_timeout().as_millis() as u64,
                    },
                );
            }
            Command::EnsureReady { timeout, reply } => {
                self.on_ensure_ready(machine, timeout, reply);
            }
            Command::Shutdown { reply } => self.on_shutdown(machine, reply),
            Command::ReconfigureAndRestart {
                timeout,
                reconfigure,
                reply,
            } => self.on_reconfigure_and_restart(machine, timeout, reconfigure, reply),
            Command::ForceStop { reply } => {
                if let Err(error) = self
                    .shared
                    .machine_manager
                    .ensure_storage_available(&self.shared.machine_name)
                {
                    let _ = reply.send(Err(error));
                    return;
                }
                self.stop_waiters.push(reply);
                self.fail_pending_reconfigures(|| {
                    EngineError::Vm("VM force-stopped before reconfigure completed".to_string())
                });
                if matches!(machine.state(), State::Removing {}) {
                    return;
                }
                // Match the old force_stop ordering: silence health checks
                // before tearing the machine down.
                self.shared.health_monitor.stop();
                self.dispatch(machine, VmEvent::ForceStop);
                self.pending_timeout = None;
                self.pending_stop = false;
            }
            Command::Activity => {
                self.dispatch(machine, VmEvent::Activity);
            }
        }
    }

    fn on_ensure_ready(
        &mut self,
        machine: &mut Machine,
        timeout: Duration,
        reply: oneshot::Sender<Result<u32>>,
    ) {
        if let Err(error) = self
            .shared
            .machine_manager
            .ensure_storage_available(&self.shared.machine_name)
        {
            let _ = reply.send(Err(error));
            return;
        }
        self.shared.record_activity();
        let state = self.public();

        if state.is_ready() {
            // Exit idle (restoring the balloon) and answer immediately.
            self.dispatch(machine, VmEvent::Activity);
            let _ = reply.send(self.shared.get_cid());
            return;
        }

        self.waiters.push(reply);

        if state.needs_start() && self.inflight.is_none() {
            let create = self.decide_create(state);
            self.dispatch(
                machine,
                VmEvent::Start {
                    create,
                    timeout_ms: timeout.as_millis() as u64,
                },
            );
        } else {
            // Booting or stopping: park. A boot in flight resolves the waiter;
            // a stop in flight defers the boot until `Stopped` lands.
            self.pending_timeout.get_or_insert(timeout);
        }
    }

    fn on_shutdown(&mut self, machine: &mut Machine, reply: oneshot::Sender<Result<()>>) {
        let state = self.public();

        match state {
            VmLifecycleState::Stopping => {
                // A stop is already in flight; resolve when it lands.
                self.stop_waiters.push(reply);
            }
            VmLifecycleState::Creating | VmLifecycleState::Starting => {
                // A boot is in flight: stop right after it lands — the old
                // implementation reached the same outcome by making `shutdown`
                // wait on `transition_lock` until the boot finished. If the
                // boot fails instead, there is nothing to stop and the waiter
                // resolves Ok.
                self.stop_waiters.push(reply);
                self.pending_stop = true;
            }
            state if state.is_ready() => {
                self.stop_waiters.push(reply);
                self.dispatch(machine, VmEvent::Stop);
            }
            _ => {
                if self.inflight.is_none() && self.has_running_physical_vm() {
                    self.stop_waiters.push(reply);
                    self.dispatch(machine, VmEvent::StopUnready);
                } else {
                    let _ = reply.send(Ok(()));
                }
            }
        }
    }

    fn on_reconfigure_and_restart(
        &mut self,
        machine: &mut Machine,
        timeout: Option<Duration>,
        reconfigure: Box<dyn FnOnce() -> Result<()> + Send>,
        reply: oneshot::Sender<Result<u32>>,
    ) {
        if let Err(error) = self
            .shared
            .machine_manager
            .ensure_storage_available(&self.shared.machine_name)
        {
            let _ = reply.send(Err(error));
            return;
        }
        self.shared.record_activity();
        let pending = PendingReconfigure {
            timeout,
            reconfigure,
            reply,
        };

        if matches!(machine.state(), State::Removing {}) {
            self.pending_reconfigures.push_back(pending);
            return;
        }

        match self.public() {
            VmLifecycleState::Stopping => {
                self.pending_reconfigures.push_back(pending);
            }
            VmLifecycleState::Creating | VmLifecycleState::Starting => {
                self.pending_reconfigures.push_back(pending);
                self.pending_stop = true;
            }
            state if state.is_ready() => {
                self.pending_reconfigures.push_back(pending);
                self.dispatch(machine, VmEvent::Stop);
            }
            _ => {
                if self.inflight.is_some() {
                    self.pending_reconfigures.push_back(pending);
                } else if self.has_running_physical_vm() {
                    self.pending_reconfigures.push_back(pending);
                    self.dispatch(machine, VmEvent::StopUnready);
                } else {
                    self.pending_reconfigures.push_back(pending);
                    self.apply_pending_reconfigures();
                    self.start_if_pending(machine);
                }
            }
        }
    }

    fn has_running_physical_vm(&self) -> bool {
        self.shared
            .machine_manager
            .get(&self.shared.machine_name)
            .is_some_and(|machine| {
                matches!(
                    machine.state,
                    crate::machine::MachineState::Running | crate::machine::MachineState::Stopping
                )
            })
    }

    pub(super) fn fail_pending_reconfigures(&mut self, make_err: impl Fn() -> EngineError) {
        while let Some(pending) = self.pending_reconfigures.pop_front() {
            let _ = pending.reply.send(Err(make_err()));
        }
    }

    fn apply_pending_reconfigures(&mut self) {
        if self.pending_reconfigures.is_empty() {
            return;
        }
        if let Err(error) = self
            .shared
            .machine_manager
            .ensure_storage_available(&self.shared.machine_name)
        {
            let msg = error.to_string();
            self.fail_pending_reconfigures(|| EngineError::invalid_state(msg.clone()));
            return;
        }
        while let Some(pending) = self.pending_reconfigures.pop_front() {
            match (pending.reconfigure)() {
                Ok(()) => {
                    let desired_timeout = pending
                        .timeout
                        .unwrap_or_else(|| self.shared.startup_timeout());
                    self.pending_timeout = Some(
                        self.pending_timeout
                            .map_or(desired_timeout, |existing| existing.max(desired_timeout)),
                    );
                    self.waiters.push(pending.reply);
                }
                Err(error) => {
                    let _ = pending.reply.send(Err(error));
                }
            }
        }
    }

    /// Aborts the in-flight sub-task (if any) and bumps the epoch so any
    /// completion it already enqueued is recognized as stale. Returns the new
    /// epoch for the next sub-task to tag its completion with.
    fn abort_inflight(&mut self) -> u64 {
        if let Some(handle) = self.inflight.take() {
            handle.abort();
        }
        self.epoch += 1;
        self.epoch
    }

    fn on_internal(&mut self, machine: &mut Machine, completion: Completion) {
        if completion.epoch != self.epoch {
            // Completion from a superseded sub-task (aborted after it had
            // already finished): the machine has moved on; ignore it.
            tracing::debug!(
                machine = %self.shared.machine_name,
                stale_epoch = completion.epoch,
                current_epoch = self.epoch,
                "dropping stale lifecycle sub-task completion"
            );
            return;
        }
        let finished = self.inflight.take();
        if self.storage_cancel.take().is_some() && !self.storage_stopping {
            // Keep the recovery boot handle until its maintenance owner joins the stop.
            self.storage_boot_done = finished;
        }
        self.storage_stopping = false;
        match completion.outcome {
            InternalEvent::AgentReady => {
                self.dispatch(machine, VmEvent::AgentReady);
                // Serve a shutdown or reconfigure that arrived mid-boot now
                // that the boot (and its waiters) have resolved.
                if std::mem::take(&mut self.pending_stop) || !self.pending_reconfigures.is_empty() {
                    self.dispatch(machine, VmEvent::Stop);
                }
            }
            InternalEvent::BootFailed(reason) => {
                self.dispatch(machine, VmEvent::Failure);
                for waiter in self.waiters.drain(..) {
                    let _ = waiter.send(Err(EngineError::Vm(reason.clone())));
                }
                // A shutdown parked behind this boot has nothing left to stop.
                if std::mem::take(&mut self.pending_stop) {
                    for waiter in self.stop_waiters.drain(..) {
                        let _ = waiter.send(Ok(()));
                    }
                }
                if !self.pending_reconfigures.is_empty() {
                    if self.has_running_physical_vm() {
                        self.dispatch(machine, VmEvent::StopUnready);
                    } else {
                        self.apply_pending_reconfigures();
                    }
                }
            }
            outcome @ (InternalEvent::Stopped | InternalEvent::Removed) => {
                self.dispatch(
                    machine,
                    match outcome {
                        InternalEvent::Removed => VmEvent::Removed,
                        _ => VmEvent::Stopped,
                    },
                );
                for waiter in self.stop_waiters.drain(..) {
                    let _ = waiter.send(Ok(()));
                }
                self.apply_pending_reconfigures();
            }
            InternalEvent::StopFailed(reason) => {
                self.dispatch(machine, VmEvent::Failure);
                for waiter in self.stop_waiters.drain(..) {
                    let _ = waiter.send(Err(EngineError::Vm(reason.clone())));
                }
                self.fail_pending_reconfigures(|| EngineError::Vm(reason.clone()));
            }
            InternalEvent::RemoveFailed(reason) => {
                self.dispatch(machine, VmEvent::Failure);
                for waiter in self.stop_waiters.drain(..) {
                    let _ = waiter.send(Err(EngineError::Vm(reason.clone())));
                }
                self.fail_pending_reconfigures(|| EngineError::Vm(reason.clone()));
                self.apply(Effect::FailWaiters(reason));
                self.pending_timeout = None;
            }
        }
        self.start_if_pending(machine);
    }

    /// Boots the VM for callers that parked while a stop (or failed stop) was
    /// in flight — the actor-model equivalent of the old `transition_lock`
    /// serialization, where a parked `ensure_ready` proceeded to boot as soon
    /// as the shutdown released the lock.
    fn start_if_pending(&mut self, machine: &mut Machine) {
        if let Err(error) = self
            .shared
            .machine_manager
            .ensure_storage_available(&self.shared.machine_name)
        {
            self.pending_timeout = None;
            for waiter in self.waiters.drain(..) {
                let _ = waiter.send(Err(EngineError::invalid_state(error.to_string())));
            }
            return;
        }
        let state = self.public();
        if self.waiters.is_empty() || !state.needs_start() || self.inflight.is_some() {
            return;
        }
        let timeout = self
            .pending_timeout
            .take()
            .unwrap_or_else(|| self.shared.startup_timeout());
        let create = self.decide_create(state);
        self.dispatch(
            machine,
            VmEvent::Start {
                create,
                timeout_ms: timeout.as_millis() as u64,
            },
        );
    }

    fn on_idle_tick(&mut self, machine: &mut Machine) {
        if !self.shared.config.auto_stop
            || *self.shared.kubernetes_hold.borrow()
            || self.shared.active_ops.load(Ordering::Acquire) > 0
            || self.public() != VmLifecycleState::Running
        {
            return;
        }
        if self.shared.idle_seconds() >= self.shared.config.idle_timeout.as_secs() {
            tracing::info!(
                "VM entered idle state after {}s of inactivity",
                self.shared.idle_seconds()
            );
            self.dispatch(machine, VmEvent::IdleTimeout);
        }
    }

    /// Detects a guest-initiated VM stop and, when it was a PSCI SYSTEM_RESET,
    /// reboots the VM in place. Only meaningful while we believe the VM is up;
    /// a guest halt/crash (`Some(false)`) is left as-is for now.
    fn on_liveness_tick(&mut self, machine: &mut Machine) {
        if !matches!(
            self.public(),
            VmLifecycleState::Running | VmLifecycleState::Idle
        ) {
            return;
        }
        if self
            .shared
            .machine_manager
            .ensure_storage_available(&self.shared.machine_name)
            .is_ok()
            && self
                .shared
                .machine_manager
                .vm_self_stopped(&self.shared.machine_name)
                == Some(true)
        {
            tracing::info!("guest requested reboot (SYSTEM_RESET); rebooting VM in place");
            let timeout_ms =
                u64::try_from(self.shared.startup_timeout().as_millis()).unwrap_or(u64::MAX);
            self.dispatch(machine, VmEvent::GuestReset { timeout_ms });
        }
    }

    /// Whether a boot from `state` must (re)create the machine first: only
    /// when no machine record exists.
    ///
    /// The lifecycle state deliberately plays no part: the machine re-enters
    /// at `NotExist` on every daemon start, while the registry may well hold
    /// the persisted machine — which must be started, not recreated
    /// (`MachineManager::create` rejects duplicate names). Config drift
    /// against the resolved boot assets is re-checked inside the boot
    /// sub-task, where resolving assets (a potential download) cannot block
    /// the actor.
    fn decide_create(&self, state: VmLifecycleState) -> bool {
        let exists = self
            .shared
            .machine_manager
            .get(&self.shared.machine_name)
            .is_some();
        if !exists && state != VmLifecycleState::NotExist {
            tracing::warn!(
                state = state.as_str(),
                "machine record missing while lifecycle state indicates existing VM; recreating"
            );
        }
        !exists
    }
}

/// The initialized statig machine driven by the actor.
type Machine = statig::blocking::InitializedStateMachine<VmLifecycle>;

#[cfg(test)]
mod tests;

//! HV-only adaptive guest file page-cache reclaim scheduler.
//!
//! On HV, guest free pages (`order >= 9`, 2 MiB) return host RAM via
//! `VIRTIO_BALLOON_F_REPORTING` + `Stage2Refresh`, but Linux retains clean
//! file page cache indefinitely while guest RAM is below watermarks. This task
//! drives the quiescence-gated `ReclaimMemory` RPC while preserving `0 Hz`
//! settled idle budgets:
//! - Dynamically checks `effective_backend() == VmBackend::Hv` on every wake
//!   and pass (safe across live `VZ <-> HV` switches) and skips whenever
//!   `system_vm_active_ops() > 0`.
//! - On `Idle` entry: waits a cancellable `10s` settle delay (letting
//!   `disk_reclaim` `FITRIM` finish before the guest I/O quiescence check),
//!   enforces a `5 min` floor, runs one `Mode::Idle` pass, then parks at `0 Hz`.
//! - While `Running`: runs bounded `Mode::Gentle` passes with exponential
//!   backoff `120s -> 240s -> 480s -> 900s` on low yield / busy / refault,
//!   resetting to `120s` on `>= 64 MiB` reclaimed or after leaving `Idle`.
//! - Parks silently (one `INFO` log, zero `WARN` spam) until VM restart on
//!   `Status::Unsupported` or 2 consecutive EOF errors on one incarnation.

use std::sync::Arc;
use std::time::Duration;

use arcbox_connect::v1::reclaim_memory_request::Mode;
use arcbox_connect::v1::reclaim_memory_response::Status;
use arcbox_connect::v1::{ReclaimMemoryRequest, ReclaimMemoryResponse};
use arcbox_core::{CoreError, Runtime, VmBackend};
use arcbox_engine::vm_lifecycle::{DEFAULT_MACHINE_NAME, VmLifecycleState};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::context::DaemonContext;

#[cfg(test)]
mod tests;

const IDLE_SETTLE_DELAY: Duration = Duration::from_secs(10);
const IDLE_MIN_INTERVAL: Duration = Duration::from_secs(5 * 60);
const RUNNING_INITIAL_INTERVAL: Duration = Duration::from_secs(120);
const RUNNING_MAX_INTERVAL: Duration = Duration::from_secs(900);
const MEANINGFUL_RECLAIM_BYTES: u64 = 64 * 1024 * 1024;
const UNSUPPORTED_EOF_THRESHOLD: u8 = 2;

/// Spawns the HV-only System VM guest memory reclaim loop.
pub fn spawn(ctx: &DaemonContext, runtime: &Arc<Runtime>) {
    let reclaimer = RuntimeReclaimer(Arc::clone(runtime));
    let vm = runtime.subscribe_system_vm_state();
    drop(tokio::spawn(reclaim_loop(
        reclaimer,
        vm,
        ctx.shutdown.clone(),
    )));
}

trait MemoryReclaimer: Clone + Send + 'static {
    fn is_hv_backend(&self) -> bool;
    fn active_ops(&self) -> usize;
    fn restart_generation(&self) -> u64;
    fn reclaim(
        &self,
        request: ReclaimMemoryRequest,
    ) -> impl Future<Output = arcbox_core::Result<ReclaimMemoryResponse>> + Send;
}

#[derive(Clone)]
struct RuntimeReclaimer(Arc<Runtime>);

impl MemoryReclaimer for RuntimeReclaimer {
    fn is_hv_backend(&self) -> bool {
        self.0.vm_lifecycle().effective_backend() == VmBackend::Hv
    }

    fn active_ops(&self) -> usize {
        self.0.system_vm_active_ops()
    }

    fn restart_generation(&self) -> u64 {
        self.0.system_vm_restart_generation()
    }

    async fn reclaim(
        &self,
        request: ReclaimMemoryRequest,
    ) -> arcbox_core::Result<ReclaimMemoryResponse> {
        self.0
            .reclaim_machine_memory(DEFAULT_MACHINE_NAME, request)
            .await
    }
}

fn is_eof_or_unsupported_error(err: &CoreError) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    if msg.contains("timeout") || msg.contains("timed out") {
        return false;
    }
    [
        "eof",
        "unexpected end",
        "closed",
        "broken pipe",
        "connection reset",
        "unknown message type",
        "unsupported",
    ]
    .iter()
    .any(|needle| msg.contains(needle))
}

fn make_request(mode: Mode) -> ReclaimMemoryRequest {
    ReclaimMemoryRequest {
        mode: mode.into(),
        allow_compact: true,
        ..Default::default()
    }
}

struct LoopState {
    parked_generation: Option<u64>,
    consecutive_eof_errors: u8,
    last_idle_reclaim: Option<Instant>,
    idle_pass_done: bool,
    was_idle: bool,
    running_interval: Duration,
    next_running_due: Option<Instant>,
}

impl LoopState {
    fn new() -> Self {
        Self {
            parked_generation: None,
            consecutive_eof_errors: 0,
            last_idle_reclaim: None,
            idle_pass_done: false,
            was_idle: false,
            running_interval: RUNNING_INITIAL_INTERVAL,
            next_running_due: None,
        }
    }

    fn reset_incarnation(&mut self) {
        self.parked_generation = None;
        self.consecutive_eof_errors = 0;
        self.idle_pass_done = false;
        self.was_idle = false;
        self.running_interval = RUNNING_INITIAL_INTERVAL;
        self.next_running_due = None;
    }

    fn record_outcome(
        &mut self,
        mode: Mode,
        generation: u64,
        result: arcbox_core::Result<ReclaimMemoryResponse>,
    ) {
        match result {
            Ok(resp) => {
                self.consecutive_eof_errors = 0;
                match resp.status.as_known() {
                    Some(Status::Unsupported) => {
                        info!(
                            detail = %resp.detail,
                            "guest memory reclaim unsupported; parking until restart"
                        );
                        self.parked_generation = Some(generation);
                    }
                    Some(Status::Reclaimed) if resp.reclaimed_bytes >= MEANINGFUL_RECLAIM_BYTES => {
                        info!(
                            ?mode,
                            reclaimed_mb = resp.reclaimed_bytes / (1024 * 1024),
                            cached_after_mb = resp.cached_after_bytes / (1024 * 1024),
                            order9_after_mb = resp.order9_free_after_bytes / (1024 * 1024),
                            compacted = resp.compacted,
                            "reclaimed guest file page cache"
                        );
                        self.running_interval = RUNNING_INITIAL_INTERVAL;
                    }
                    status => {
                        debug!(
                            ?mode,
                            ?status,
                            reclaimed_bytes = resp.reclaimed_bytes,
                            detail = %resp.detail,
                            "memory reclaim below threshold; backing off"
                        );
                        self.running_interval =
                            (self.running_interval * 2).min(RUNNING_MAX_INTERVAL);
                    }
                }
            }
            Err(err) => {
                if is_eof_or_unsupported_error(&err) {
                    self.consecutive_eof_errors = self.consecutive_eof_errors.saturating_add(1);
                    if self.consecutive_eof_errors >= UNSUPPORTED_EOF_THRESHOLD {
                        info!(
                            error = %err,
                            "guest agent lacks ReclaimMemory support; parking until VM restart"
                        );
                        self.parked_generation = Some(generation);
                        return;
                    }
                } else {
                    self.consecutive_eof_errors = 0;
                }
                debug!(?mode, error = %err, "guest memory reclaim failed; backing off");
                self.running_interval = (self.running_interval * 2).min(RUNNING_MAX_INTERVAL);
            }
        }
    }
}

async fn wait_state_or_shutdown(
    vm: &mut watch::Receiver<VmLifecycleState>,
    shutdown: &CancellationToken,
) -> bool {
    tokio::select! {
        () = shutdown.cancelled() => false,
        changed = vm.changed() => changed.is_ok(),
    }
}

async fn reclaim_loop<R: MemoryReclaimer>(
    reclaimer: R,
    mut vm: watch::Receiver<VmLifecycleState>,
    shutdown: CancellationToken,
) {
    let mut s = LoopState::new();
    loop {
        let state = *vm.borrow_and_update();
        let generation = reclaimer.restart_generation();
        if !state.is_ready() {
            s.reset_incarnation();
            if !wait_state_or_shutdown(&mut vm, &shutdown).await {
                break;
            }
            continue;
        }
        if s.parked_generation.is_some_and(|g| g != generation) {
            s.reset_incarnation();
        }
        if !reclaimer.is_hv_backend() || s.parked_generation == Some(generation) {
            if !wait_state_or_shutdown(&mut vm, &shutdown).await {
                break;
            }
            continue;
        }

        match state {
            VmLifecycleState::Idle => {
                s.was_idle = true;
                s.next_running_due = None;
                let within_floor = s
                    .last_idle_reclaim
                    .is_some_and(|at| at.elapsed() < IDLE_MIN_INTERVAL);
                if s.idle_pass_done || within_floor {
                    s.idle_pass_done = true;
                    if !wait_state_or_shutdown(&mut vm, &shutdown).await {
                        break;
                    }
                    continue;
                }
                let settled = tokio::select! {
                    () = shutdown.cancelled() => return,
                    changed = vm.changed() => if changed.is_err() { return } else { false },
                    () = tokio::time::sleep(IDLE_SETTLE_DELAY) => true,
                };
                if !settled
                    || *vm.borrow_and_update() != VmLifecycleState::Idle
                    || !reclaimer.is_hv_backend()
                {
                    continue;
                }
                s.idle_pass_done = true;
                if reclaimer.active_ops() > 0 {
                    debug!("skipping idle memory reclaim: active host operations in flight");
                    continue;
                }
                s.last_idle_reclaim = Some(Instant::now());
                let res = reclaimer.reclaim(make_request(Mode::Idle)).await;
                s.record_outcome(Mode::Idle, generation, res);
            }
            VmLifecycleState::Running => {
                if s.was_idle {
                    s.was_idle = false;
                    s.idle_pass_done = false;
                    s.running_interval = RUNNING_INITIAL_INTERVAL;
                    s.next_running_due = Some(Instant::now() + s.running_interval);
                }
                let due = *s
                    .next_running_due
                    .get_or_insert_with(|| Instant::now() + s.running_interval);
                let fired = tokio::select! {
                    () = shutdown.cancelled() => return,
                    changed = vm.changed() => if changed.is_err() { return } else { false },
                    () = tokio::time::sleep_until(due) => true,
                };
                if !fired
                    || *vm.borrow_and_update() != VmLifecycleState::Running
                    || !reclaimer.is_hv_backend()
                {
                    continue;
                }
                if reclaimer.active_ops() == 0 {
                    let res = reclaimer.reclaim(make_request(Mode::Gentle)).await;
                    s.record_outcome(Mode::Gentle, generation, res);
                }
                s.next_running_due = Some(Instant::now() + s.running_interval);
            }
            _ => {
                if !wait_state_or_shutdown(&mut vm, &shutdown).await {
                    break;
                }
            }
        }
    }
}

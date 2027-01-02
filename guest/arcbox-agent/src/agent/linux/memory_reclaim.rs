//! Linux handler for the `ReclaimMemory` RPC.
//!
//! Runs on a dedicated OS thread (mirroring `disk::handle_disk_trim`) so
//! synchronous `/sys/fs/cgroup/memory.reclaim` and `/proc/sys/vm/compact_memory`
//! writes never stall tokio workers. Pure planning and quiescence logic live in
//! [`crate::memory_reclaim`].

use std::io::ErrorKind;
use std::time::{Duration, Instant};

use arcbox_connect::v1::reclaim_memory_request::Mode;
use arcbox_connect::v1::reclaim_memory_response::Status;
use arcbox_connect::v1::{ReclaimMemoryRequest, ReclaimMemoryResponse};

use crate::agent::Guest;
use crate::memory_reclaim::{
    MAX_REFAULT_PAGES_PER_STEP, MIB, QUIESCE_MAX_PSI_MEM_SOME_AVG10, QuiescenceSample, ReclaimMode,
    assess_quiescence, compute_window_rates, parse_buddyinfo, parse_file_refaults,
    parse_mem_snapshot, parse_psi_some_avg10, plan_reclaim, should_compact,
};
use crate::rpc::{ErrorResponse, RpcResponse};
use crate::stats::{is_container_id, parse_cpu_ticks, parse_diskstats, parse_loadavg1};

const CGROUP_MEMORY_RECLAIM: &str = "/sys/fs/cgroup/memory.reclaim";
const PROC_COMPACT_MEMORY: &str = "/proc/sys/vm/compact_memory";
const PROC_DROP_CACHES: &str = "/proc/sys/vm/drop_caches";
const DOCKER_CGROUP_ROOT: &str = "/sys/fs/cgroup/docker";
const QUIESCE_WINDOW: Duration = Duration::from_millis(250);
const MAX_PASS_DURATION: Duration = Duration::from_secs(15);

/// Handles a `ReclaimMemory` RPC request on the System VM.
pub(super) async fn handle_reclaim_memory(req: ReclaimMemoryRequest, guest: Guest) -> RpcResponse {
    if guest != Guest::SystemVm {
        return RpcResponse::ReclaimMemory(ReclaimMemoryResponse {
            status: Status::Unsupported.into(),
            detail: "memory reclaim is supported on the System VM only".into(),
            ..Default::default()
        });
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("memory-reclaim".into())
        .spawn(move || {
            let _ = tx.send(reclaim_system_vm(req));
        });
    match spawned {
        Ok(_) => rx.await.map_or_else(
            |_| RpcResponse::Error(ErrorResponse::new(500, "memory reclaim thread exited")),
            RpcResponse::ReclaimMemory,
        ),
        Err(e) => RpcResponse::Error(ErrorResponse::new(
            500,
            format!("spawn memory reclaim thread: {e}"),
        )),
    }
}

fn reclaim_system_vm(req: ReclaimMemoryRequest) -> ReclaimMemoryResponse {
    let Some(mem_before) = read_mem_snapshot() else {
        return unsupported("failed to parse /proc/meminfo");
    };
    let buddy_before = read_buddyinfo();
    let refaults_before = read_file_refaults().unwrap_or(0);
    let running_containers = count_running_containers();
    let mode = match req.mode.as_known() {
        Some(Mode::Idle) => ReclaimMode::Idle,
        _ => ReclaimMode::Gentle,
    };

    let Some(plan) = plan_reclaim(
        mode,
        &mem_before,
        running_containers,
        req.max_reclaim_bytes,
        req.min_cache_reserve_bytes,
    ) else {
        return build_response(
            Status::NothingToReclaim,
            mem_before,
            mem_before,
            buddy_before,
            buddy_before,
            0,
            false,
            "clean cache within reserve".into(),
        );
    };

    if let Err(reason) = check_quiescence() {
        tracing::debug!(reason, "skipping memory reclaim: guest busy");
        return build_response(
            Status::SkippedBusy,
            mem_before,
            mem_before,
            buddy_before,
            buddy_before,
            0,
            false,
            reason.into(),
        );
    }

    let started = Instant::now();
    let mut remaining = plan.target;
    let mut step_refaults_prev = read_file_refaults().unwrap_or(refaults_before);
    let mut aborted_refault = false;
    let mut detail = String::new();

    while remaining > 0 && started.elapsed() < MAX_PASS_DURATION {
        let step = remaining.min(plan.step);
        match std::fs::write(CGROUP_MEMORY_RECLAIM, format!("{step}\n")) {
            Ok(()) => {
                let refaults_now = read_file_refaults().unwrap_or(step_refaults_prev);
                let delta = refaults_now.saturating_sub(step_refaults_prev);
                step_refaults_prev = refaults_now;
                let mem_psi = read_psi_some("/proc/pressure/memory");
                if delta > MAX_REFAULT_PAGES_PER_STEP
                    || mem_psi.is_some_and(|v| v >= QUIESCE_MAX_PSI_MEM_SOME_AVG10)
                {
                    aborted_refault = true;
                    detail = format!("aborted on refault/pressure (delta_pages={delta})");
                    break;
                }
                if let Some(mem_now) = read_mem_snapshot()
                    && mem_now.clean_file_cache_bytes() <= plan.reserve
                {
                    break;
                }
                remaining = remaining.saturating_sub(step);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if running_containers == 0 {
                    // Fallback only when cgroup v2 `memory.reclaim` is absent
                    // AND zero containers are running.
                    // SAFETY: `sync()` takes no arguments and flushes dirty buffers.
                    unsafe { libc::sync() };
                    if let Err(drop_err) = std::fs::write(PROC_DROP_CACHES, b"3\n") {
                        return unsupported(&format!(
                            "cgroup memory.reclaim absent and drop_caches failed: {drop_err}"
                        ));
                    }
                    detail = "fallback drop_caches=3 (no cgroup memory.reclaim)".into();
                    break;
                }
                return unsupported("cgroup v2 memory.reclaim unavailable while containers run");
            }
            Err(e) => {
                detail = format!("cgroup memory.reclaim stopped: {e}");
                break;
            }
        }
    }

    let mem_mid = read_mem_snapshot().unwrap_or(mem_before);
    let buddy_mid = read_buddyinfo();
    let reclaimed_mid = mem_before
        .clean_file_cache_bytes()
        .saturating_sub(mem_mid.clean_file_cache_bytes());

    let compacted = !aborted_refault
        && should_compact(req.allow_compact, reclaimed_mid, &buddy_mid)
        && std::fs::write(PROC_COMPACT_MEMORY, b"1\n")
            .map_err(|e| tracing::debug!(error = %e, "compact_memory write failed"))
            .is_ok();

    let mem_after = read_mem_snapshot().unwrap_or(mem_mid);
    let buddy_after = read_buddyinfo();
    let refaults_after = read_file_refaults().unwrap_or(step_refaults_prev);
    let total_refaults = refaults_after.saturating_sub(refaults_before);
    let reclaimed = mem_before
        .clean_file_cache_bytes()
        .saturating_sub(mem_after.clean_file_cache_bytes());

    let status = if aborted_refault {
        Status::AbortedRefault
    } else if reclaimed > 0 || compacted {
        Status::Reclaimed
    } else {
        Status::NothingToReclaim
    };

    if reclaimed >= 64 * MIB || aborted_refault {
        tracing::info!(
            ?status,
            reclaimed_mb = reclaimed / MIB,
            cached_before_mb = mem_before.clean_file_cache_bytes() / MIB,
            cached_after_mb = mem_after.clean_file_cache_bytes() / MIB,
            order9_after_mb = buddy_after.high_order_free_bytes / MIB,
            refault_pages = total_refaults,
            compacted,
            running_containers,
            "guest memory reclaim pass completed"
        );
    }

    build_response(
        status,
        mem_before,
        mem_after,
        buddy_before,
        buddy_after,
        total_refaults,
        compacted,
        detail,
    )
}

fn check_quiescence() -> Result<(), &'static str> {
    let cpu0 = read_cpu_ticks().ok_or("stat unreadable")?;
    let disk0 = read_diskstats();
    let started = Instant::now();
    std::thread::sleep(QUIESCE_WINDOW);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let cpu1 = read_cpu_ticks().ok_or("stat unreadable")?;
    let disk1 = read_diskstats();
    let loadavg1 = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| parse_loadavg1(&s))
        .ok_or("loadavg unreadable")?;
    let mem = read_mem_snapshot().ok_or("meminfo unreadable")?;
    let (cpu_busy_pct, disk_bytes_per_sec) =
        compute_window_rates(cpu0, cpu1, disk0, disk1, elapsed_ms);
    assess_quiescence(&QuiescenceSample {
        loadavg1,
        cpu_busy_pct,
        disk_bytes_per_sec,
        dirty_bytes: mem.dirty,
        psi_mem_some_avg10: read_psi_some("/proc/pressure/memory"),
        psi_io_some_avg10: read_psi_some("/proc/pressure/io"),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_response(
    status: Status,
    mem_before: crate::memory_reclaim::MemSnapshot,
    mem_after: crate::memory_reclaim::MemSnapshot,
    buddy_before: crate::memory_reclaim::BuddySnapshot,
    buddy_after: crate::memory_reclaim::BuddySnapshot,
    refault_pages: u64,
    compacted: bool,
    detail: String,
) -> ReclaimMemoryResponse {
    ReclaimMemoryResponse {
        status: status.into(),
        reclaimed_bytes: mem_before
            .clean_file_cache_bytes()
            .saturating_sub(mem_after.clean_file_cache_bytes()),
        cached_before_bytes: mem_before.clean_file_cache_bytes(),
        cached_after_bytes: mem_after.clean_file_cache_bytes(),
        mem_free_before_bytes: mem_before.free,
        mem_free_after_bytes: mem_after.free,
        order9_free_before_bytes: buddy_before.high_order_free_bytes,
        order9_free_after_bytes: buddy_after.high_order_free_bytes,
        refault_pages,
        compacted,
        detail,
        ..Default::default()
    }
}

fn unsupported(detail: &str) -> ReclaimMemoryResponse {
    ReclaimMemoryResponse {
        status: Status::Unsupported.into(),
        detail: detail.into(),
        ..Default::default()
    }
}

fn read_mem_snapshot() -> Option<crate::memory_reclaim::MemSnapshot> {
    parse_mem_snapshot(&std::fs::read_to_string("/proc/meminfo").ok()?)
}
fn read_buddyinfo() -> crate::memory_reclaim::BuddySnapshot {
    std::fs::read_to_string("/proc/buddyinfo")
        .map_or_else(|_| Default::default(), |s| parse_buddyinfo(&s))
}
fn read_file_refaults() -> Option<u64> {
    parse_file_refaults(&std::fs::read_to_string("/proc/vmstat").ok()?)
}
fn read_cpu_ticks() -> Option<(u64, u64)> {
    parse_cpu_ticks(&std::fs::read_to_string("/proc/stat").ok()?)
}
fn read_diskstats() -> (u64, u64) {
    std::fs::read_to_string("/proc/diskstats").map_or((0, 0), |s| parse_diskstats(&s))
}
fn read_psi_some(path: &str) -> Option<f64> {
    parse_psi_some_avg10(&std::fs::read_to_string(path).ok()?)
}

/// Counts live Docker containers by checking non-empty `cgroup.procs` files
/// under `/sys/fs/cgroup/docker/<64-hex-id>`.
fn count_running_containers() -> usize {
    let Ok(entries) = std::fs::read_dir(DOCKER_CGROUP_ROOT) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(is_container_id)
                && std::fs::read_to_string(entry.path().join("cgroup.procs"))
                    .is_ok_and(|procs| !procs.trim().is_empty())
        })
        .count()
}

//! In-guest file page-cache reclaim policy and `/proc` parsers (pure logic).
//!
//! Kept platform-neutral so parsing, quiescence gating, stepped reclaim
//! planning, and buddy-compaction heuristics are unit-tested on macOS and
//! Linux alike. The Linux RPC handler (`agent::linux::memory_reclaim`) owns
//! `/proc` reads, `/sys/fs/cgroup/memory.reclaim` writes, and compaction.

pub const MIB: u64 = 1024 * 1024;
pub const PAGE_SIZE: u64 = 4096;
/// Linux `pageblock_order = 9` (`2 MiB`) reported by `VIRTIO_BALLOON_F_REPORTING`.
pub const PAGE_REPORTING_ORDER: usize = 9;

pub const RECLAIM_STEP_BYTES: u64 = 256 * MIB;
pub const MIN_RECLAIM_WORTHWHILE_BYTES: u64 = 64 * MIB;
pub const GENTLE_MAX_RECLAIM_BYTES: u64 = 2048 * MIB;
pub const IDLE_MAX_RECLAIM_BYTES: u64 = 4096 * MIB;
pub const RUNNING_CACHE_RESERVE_FLOOR: u64 = 256 * MIB;
pub const IDLE_EMPTY_CACHE_RESERVE: u64 = 128 * MIB;
/// File refault delta (`8 MiB` in 4 KiB pages) per step that aborts the pass.
pub const MAX_REFAULT_PAGES_PER_STEP: u64 = 2048;
pub const COMPACT_MIN_RECLAIMED_BYTES: u64 = 64 * MIB;
pub const COMPACT_MIN_FRAGMENTED_FREE_BYTES: u64 = 128 * MIB;

pub const QUIESCE_MAX_LOADAVG1: f64 = 1.0;
pub const QUIESCE_MAX_CPU_BUSY_PCT: f64 = 15.0;
pub const QUIESCE_MAX_DISK_BYTES_PER_SEC: u64 = MIB;
pub const QUIESCE_MAX_DIRTY_BYTES: u64 = 64 * MIB;
pub const QUIESCE_MAX_PSI_MEM_SOME_AVG10: f64 = 1.0;
pub const QUIESCE_MAX_PSI_IO_SOME_AVG10: f64 = 5.0;

/// Reclaim mode requested by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimMode {
    Gentle,
    Idle,
}

/// Relevant `/proc/meminfo` fields in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemSnapshot {
    pub total: u64,
    pub free: u64,
    pub available: u64,
    pub cached: u64,
    pub shmem: u64,
    pub dirty: u64,
    pub sreclaimable: u64,
}

impl MemSnapshot {
    /// Clean reclaimable file + slab cache: `(Cached + SReclaimable) - Shmem - Dirty`.
    #[must_use]
    pub const fn clean_file_cache_bytes(&self) -> u64 {
        self.cached
            .saturating_add(self.sreclaimable)
            .saturating_sub(self.shmem)
            .saturating_sub(self.dirty)
    }
}

/// Free memory split across buddy orders `0..9` vs `>= 9` (`2 MiB`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuddySnapshot {
    pub low_order_free_bytes: u64,
    pub high_order_free_bytes: u64,
}

/// Guest activity signals evaluated by [`assess_quiescence`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuiescenceSample {
    pub loadavg1: f64,
    pub cpu_busy_pct: f64,
    pub disk_bytes_per_sec: u64,
    pub dirty_bytes: u64,
    pub psi_mem_some_avg10: Option<f64>,
    pub psi_io_some_avg10: Option<f64>,
}

/// Plan (in bytes) for a single stepped reclaim pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReclaimPlan {
    pub target: u64,
    pub reserve: u64,
    pub step: u64,
}

/// Parses `/proc/meminfo` fields needed for reclaim planning and telemetry.
#[must_use]
pub fn parse_mem_snapshot(meminfo: &str) -> Option<MemSnapshot> {
    let (mut snap, mut has_total, mut has_free) = (MemSnapshot::default(), false, false);
    for line in meminfo.lines() {
        let mut parts = line.split_ascii_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(kb) = val.parse::<u64>() else {
            continue;
        };
        let bytes = kb.saturating_mul(1024);
        match key {
            "MemTotal:" => (snap.total, has_total) = (bytes, true),
            "MemFree:" => (snap.free, has_free) = (bytes, true),
            "MemAvailable:" => snap.available = bytes,
            "Cached:" => snap.cached = bytes,
            "Shmem:" => snap.shmem = bytes,
            "Dirty:" => snap.dirty = bytes,
            "SReclaimable:" => snap.sreclaimable = bytes,
            _ => {}
        }
    }
    (has_total && has_free && snap.total > 0).then_some(snap)
}

/// Parses `/proc/buddyinfo` into free bytes below and at/above `order 9` (`2 MiB`).
#[must_use]
pub fn parse_buddyinfo(buddyinfo: &str) -> BuddySnapshot {
    let mut snap = BuddySnapshot::default();
    for line in buddyinfo.lines() {
        let Some((_, rest)) = line.split_once("zone") else {
            continue;
        };
        for (order, token) in rest.split_ascii_whitespace().skip(1).enumerate() {
            let Ok(blocks) = token.parse::<u64>() else {
                break;
            };
            let Some(block_bytes) = (order < 52).then(|| PAGE_SIZE << order) else {
                break;
            };
            let bytes = blocks.saturating_mul(block_bytes);
            if order < PAGE_REPORTING_ORDER {
                snap.low_order_free_bytes = snap.low_order_free_bytes.saturating_add(bytes);
            } else {
                snap.high_order_free_bytes = snap.high_order_free_bytes.saturating_add(bytes);
            }
        }
    }
    snap
}

/// Parses cumulative file workingset refaults from `/proc/vmstat`.
#[must_use]
pub fn parse_file_refaults(vmstat: &str) -> Option<u64> {
    let mut file_refaults: Option<u64> = None;
    let mut combined: Option<u64> = None;
    for line in vmstat.lines() {
        let mut parts = line.split_ascii_whitespace();
        let (Some(name), Some(val)) = (parts.next(), parts.next()) else {
            continue;
        };
        match name {
            "workingset_refault_file" => file_refaults = val.parse().ok(),
            "workingset_refault" => combined = val.parse().ok(),
            _ => {}
        }
    }
    file_refaults.or(combined)
}

/// Parses `some avg10` percentage from `/proc/pressure/{memory,io}` (optional).
#[must_use]
pub fn parse_psi_some_avg10(pressure: &str) -> Option<f64> {
    let line = pressure.lines().find(|l| l.starts_with("some "))?;
    let val = line
        .split_ascii_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?;
    let parsed: f64 = val.parse().ok()?;
    parsed.is_finite().then_some(parsed)
}

/// Computes `(cpu_busy_pct, disk_bytes_per_sec)` across two `/proc` samples.
#[must_use]
pub fn compute_window_rates(
    prev_cpu: (u64, u64),
    next_cpu: (u64, u64),
    prev_disk: (u64, u64),
    next_disk: (u64, u64),
    elapsed_ms: u64,
) -> (f64, u64) {
    let busy_delta = next_cpu.0.saturating_sub(prev_cpu.0);
    let total_delta = next_cpu.1.saturating_sub(prev_cpu.1);
    let cpu_busy_pct = if total_delta > 0 {
        (busy_delta as f64 / total_delta as f64) * 100.0
    } else {
        0.0
    };
    let disk_delta = next_disk
        .0
        .saturating_sub(prev_disk.0)
        .saturating_add(next_disk.1.saturating_sub(prev_disk.1));
    let disk_bytes_per_sec = if elapsed_ms > 0 {
        disk_delta
            .saturating_mul(1000)
            .checked_div(elapsed_ms)
            .unwrap_or(u64::MAX)
    } else {
        0
    };
    (cpu_busy_pct, disk_bytes_per_sec)
}

/// Returns `Ok(())` when the guest is quiescent enough for cache reclamation.
pub fn assess_quiescence(sample: &QuiescenceSample) -> Result<(), &'static str> {
    if !sample.loadavg1.is_finite() || sample.loadavg1 >= QUIESCE_MAX_LOADAVG1 {
        return Err("loadavg1 busy");
    }
    if !sample.cpu_busy_pct.is_finite() || sample.cpu_busy_pct >= QUIESCE_MAX_CPU_BUSY_PCT {
        return Err("cpu busy");
    }
    if sample.disk_bytes_per_sec >= QUIESCE_MAX_DISK_BYTES_PER_SEC {
        return Err("disk io busy");
    }
    if sample.dirty_bytes > QUIESCE_MAX_DIRTY_BYTES {
        return Err("dirty cache high");
    }
    if sample
        .psi_mem_some_avg10
        .is_some_and(|v| v >= QUIESCE_MAX_PSI_MEM_SOME_AVG10)
    {
        return Err("memory psi elevated");
    }
    if sample
        .psi_io_some_avg10
        .is_some_and(|v| v >= QUIESCE_MAX_PSI_IO_SOME_AVG10)
    {
        return Err("io psi elevated");
    }
    Ok(())
}

/// Plans a bounded reclaim pass, or `None` if clean cache is within reserve.
#[must_use]
pub fn plan_reclaim(
    mode: ReclaimMode,
    mem: &MemSnapshot,
    running_containers: usize,
    max_reclaim_override: u64,
    min_reserve_override: u64,
) -> Option<ReclaimPlan> {
    let reserve_bytes = if min_reserve_override > 0 {
        min_reserve_override
    } else if mode == ReclaimMode::Idle && running_containers == 0 {
        IDLE_EMPTY_CACHE_RESERVE
    } else {
        RUNNING_CACHE_RESERVE_FLOOR.max(mem.total / 10)
    };
    let reclaimable = mem.clean_file_cache_bytes().saturating_sub(reserve_bytes);
    let cap = match (max_reclaim_override, mode) {
        (0, ReclaimMode::Gentle) => GENTLE_MAX_RECLAIM_BYTES,
        (0, ReclaimMode::Idle) => IDLE_MAX_RECLAIM_BYTES,
        (v, _) => v,
    };
    let target_bytes = reclaimable.min(cap);
    (target_bytes >= MIN_RECLAIM_WORTHWHILE_BYTES).then_some(ReclaimPlan {
        target: target_bytes,
        reserve: reserve_bytes,
        step: RECLAIM_STEP_BYTES.min(target_bytes),
    })
}

/// Decides whether to trigger `/proc/sys/vm/compact_memory` after reclaiming.
#[must_use]
pub const fn should_compact(
    allow_compact: bool,
    reclaimed_bytes: u64,
    buddy: &BuddySnapshot,
) -> bool {
    allow_compact
        && reclaimed_bytes >= COMPACT_MIN_RECLAIMED_BYTES
        && buddy.low_order_free_bytes >= COMPACT_MIN_FRAGMENTED_FREE_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * MIB;

    #[test]
    fn mem_snapshot_and_buddyinfo_and_vmstat_and_psi_parse() {
        let meminfo = "\
MemTotal:        4096000 kB
MemFree:          512000 kB
MemAvailable:    3584000 kB
Cached:          3072000 kB
Dirty:             16384 kB
Shmem:            262144 kB
SReclaimable:     131072 kB
";
        let snap = parse_mem_snapshot(meminfo).unwrap();
        assert_eq!(snap.total, 4_096_000 * 1024);
        assert_eq!(
            snap.clean_file_cache_bytes(),
            (3_072_000 + 131_072 - 262_144 - 16_384) * 1024
        );
        assert!(parse_mem_snapshot("MemFree: 100 kB\n").is_none());

        let buddy = parse_buddyinfo(
            "Node 0, zone      DMA     10   5   2   1   0   0   0   0   0   2   1\n\
             Node 0, zone   Normal      0   0   0   0   0   0   0   0  16   3   0\n",
        );
        assert_eq!(buddy.low_order_free_bytes, 144 * 1024 + 16 * MIB);
        assert_eq!(buddy.high_order_free_bytes, 14 * MIB);

        assert_eq!(
            parse_file_refaults("workingset_refault_anon 50\nworkingset_refault_file 120\n"),
            Some(120)
        );
        assert_eq!(parse_file_refaults("workingset_refault 77\n"), Some(77));
        assert_eq!(parse_file_refaults("pgfault 99\n"), None);

        assert_eq!(
            parse_psi_some_avg10("some avg10=0.45 avg60=0.10\nfull avg10=0.00\n"),
            Some(0.45)
        );
        assert_eq!(parse_psi_some_avg10("full avg10=1.00\n"), None);
    }

    #[test]
    fn quiescence_gates_all_signals_and_tolerates_missing_psi() {
        let sample = |load, cpu, disk, dirty, pmem, pio| QuiescenceSample {
            loadavg1: load,
            cpu_busy_pct: cpu,
            disk_bytes_per_sec: disk,
            dirty_bytes: dirty,
            psi_mem_some_avg10: pmem,
            psi_io_some_avg10: pio,
        };
        assert!(assess_quiescence(&sample(0.12, 2.5, 128 * 1024, 4 * MIB, None, None)).is_ok());
        assert!(assess_quiescence(&sample(1.0, 2.5, 0, 0, None, None)).is_err());
        assert!(assess_quiescence(&sample(0.1, 15.0, 0, 0, None, None)).is_err());
        assert!(assess_quiescence(&sample(0.1, 2.5, MIB, 0, None, None)).is_err());
        assert!(assess_quiescence(&sample(0.1, 2.5, 0, 65 * MIB, None, None)).is_err());
        assert!(assess_quiescence(&sample(0.1, 2.5, 0, 0, Some(1.5), None)).is_err());
        assert!(assess_quiescence(&sample(0.1, 2.5, 0, 0, None, Some(5.0))).is_err());
    }

    #[test]
    fn plan_reclaim_and_should_compact_and_window_rates() {
        let mem = |cached| MemSnapshot {
            total: 4 * GIB,
            cached,
            ..Default::default()
        };
        let gentle = plan_reclaim(ReclaimMode::Gentle, &mem(3 * GIB), 0, 0, 0).unwrap();
        assert_eq!(
            (gentle.reserve, gentle.target, gentle.step),
            ((4 * GIB) / 10, GENTLE_MAX_RECLAIM_BYTES, RECLAIM_STEP_BYTES)
        );
        let idle_empty = plan_reclaim(ReclaimMode::Idle, &mem(3 * GIB), 0, 0, 0).unwrap();
        assert_eq!(
            (idle_empty.reserve, idle_empty.target),
            (IDLE_EMPTY_CACHE_RESERVE, 3 * GIB - IDLE_EMPTY_CACHE_RESERVE)
        );
        assert_eq!(
            plan_reclaim(ReclaimMode::Idle, &mem(3 * GIB), 1, 0, 0)
                .unwrap()
                .reserve,
            (4 * GIB) / 10
        );
        assert_eq!(
            plan_reclaim(ReclaimMode::Idle, &mem(160 * MIB), 0, 0, 0),
            None
        );

        let frag = BuddySnapshot {
            low_order_free_bytes: 256 * MIB,
            high_order_free_bytes: 64 * MIB,
        };
        let unfrag = BuddySnapshot {
            low_order_free_bytes: 32 * MIB,
            high_order_free_bytes: 512 * MIB,
        };
        assert!(should_compact(true, 128 * MIB, &frag));
        assert!(!should_compact(false, 128 * MIB, &frag));
        assert!(!should_compact(true, 32 * MIB, &frag));
        assert!(!should_compact(true, 128 * MIB, &unfrag));

        assert_eq!(
            compute_window_rates((10, 100), (10, 100), (0, 0), (0, 0), 250),
            (0.0, 0)
        );
        let (cpu, disk) = compute_window_rates(
            (100, 1000),
            (125, 1100),
            (0, 0),
            (256 * 1024, 256 * 1024),
            250,
        );
        assert!((cpu - 25.0).abs() < 1e-6);
        assert_eq!(disk, 2 * MIB);
    }
}

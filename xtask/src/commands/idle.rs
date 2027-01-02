//! Idle-cost sampler for a running process (typically `arcbox-daemon`).
//!
//! The idle targets are hard numbers (CPU <0.05%, memory <150 MB); R3
//! (tickless WFI, event-driven workers) needs a measurement to prove
//! progress. CPU% is computed from the `ps` cputime delta over the
//! sampling window — not `%cpu`, whose decaying average hides short
//! windows. When VZ Virtualization XPC children are present under `--pid`,
//! daemon-only, per-XPC, and combined totals are reported alongside so HV
//! (in-process vCPUs) and VZ (separate XPC vCPUs) compare apples-to-apples.

use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::IdleArgs;

const CPU_TARGET_PERCENT: f64 = 0.05;
const RSS_TARGET_MB: f64 = 150.0;
const VZ_XPC_PROCESS_NAME: &str = "com.apple.Virtualization.VirtualMachine";

#[derive(Debug, Clone, Copy)]
struct ProcessSample {
    pid: u32,
    cpu_percent: f64,
    rss_mb: f64,
}

impl ProcessSample {
    fn from_delta(pid: u32, cpu_delta_secs: f64, wall_secs: f64, rss_kb: u64) -> Self {
        Self {
            pid,
            cpu_percent: cpu_delta_secs.max(0.0) / wall_secs * 100.0,
            rss_mb: rss_kb as f64 / 1024.0,
        }
    }
}

pub fn run(args: IdleArgs) -> Result<()> {
    let (cpu_before, _) = sample(args.pid)?;
    let xpc_before = sample_vz_xpc_children(args.pid);

    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(args.seconds));
    let wall = started.elapsed().as_secs_f64();

    let (cpu_after, rss_kb) = sample(args.pid)?;
    let daemon = ProcessSample::from_delta(args.pid, cpu_after - cpu_before, wall, rss_kb);
    let xpc_samples: Vec<ProcessSample> = xpc_before
        .into_iter()
        .filter_map(|(pid, before)| {
            let (after, rss) = sample(pid).ok()?;
            Some(ProcessSample::from_delta(pid, after - before, wall, rss))
        })
        .collect();

    for line in format_report(daemon, &xpc_samples, wall) {
        println!("{line}");
    }
    Ok(())
}

/// Captures `(pid, cputime_secs)` for each VZ Virtualization XPC child of `pid`.
fn sample_vz_xpc_children(pid: u32) -> Vec<(u32, f64)> {
    let Ok(output) = Command::new("pgrep")
        .args(["-P", &pid.to_string()])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_pid_list(&String::from_utf8_lossy(&output.stdout))
        .into_iter()
        .filter(|&child| {
            Command::new("ps")
                .args(["-o", "comm=", "-p", &child.to_string()])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .is_some_and(|out| is_vz_xpc_comm(&String::from_utf8_lossy(&out.stdout)))
        })
        .filter_map(|child| Some((child, sample(child).ok()?.0)))
        .collect()
}

fn verdict(value: f64, target: f64) -> &'static str {
    if value < target { "OK" } else { "MISS" }
}

fn format_report(daemon: ProcessSample, xpc: &[ProcessSample], wall: f64) -> Vec<String> {
    if xpc.is_empty() {
        return vec![
            format!(
                "[idle] pid={} window={wall:.0}s cpu={:.3}% rss={:.1}MB",
                daemon.pid, daemon.cpu_percent, daemon.rss_mb
            ),
            format!(
                "[idle] targets: cpu <{CPU_TARGET_PERCENT:.2}% [{}], rss <{RSS_TARGET_MB:.0}MB [{}]",
                verdict(daemon.cpu_percent, CPU_TARGET_PERCENT),
                verdict(daemon.rss_mb, RSS_TARGET_MB),
            ),
        ];
    }

    let total_cpu = daemon.cpu_percent + xpc.iter().map(|s| s.cpu_percent).sum::<f64>();
    let total_rss = daemon.rss_mb + xpc.iter().map(|s| s.rss_mb).sum::<f64>();
    let mut lines = Vec::with_capacity(xpc.len() + 3);
    lines.push(format!(
        "[idle] pid={} window={wall:.0}s cpu={:.3}% rss={:.1}MB (daemon-only)",
        daemon.pid, daemon.cpu_percent, daemon.rss_mb
    ));
    for child in xpc {
        lines.push(format!(
            "[idle] vz-xpc pid={} window={wall:.0}s cpu={:.3}% rss={:.1}MB",
            child.pid, child.cpu_percent, child.rss_mb
        ));
    }
    lines.push(format!(
        "[idle] total window={wall:.0}s cpu={total_cpu:.3}% rss={total_rss:.1}MB (daemon + {} vz-xpc)",
        xpc.len()
    ));
    lines.push(format!(
        "[idle] targets: cpu <{CPU_TARGET_PERCENT:.2}% [{}], rss <{RSS_TARGET_MB:.0}MB [{}] (total; daemon-only: cpu [{}], rss [{}])",
        verdict(total_cpu, CPU_TARGET_PERCENT),
        verdict(total_rss, RSS_TARGET_MB),
        verdict(daemon.cpu_percent, CPU_TARGET_PERCENT),
        verdict(daemon.rss_mb, RSS_TARGET_MB),
    ));
    lines
}

fn parse_pid_list(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .filter_map(|token| token.parse::<u32>().ok())
        .collect()
}

fn is_vz_xpc_comm(comm: &str) -> bool {
    comm.trim()
        .rsplit('/')
        .next()
        .is_some_and(|name| name == VZ_XPC_PROCESS_NAME)
}

/// Returns (cumulative CPU seconds, RSS KiB) for `pid`.
fn sample(pid: u32) -> Result<(f64, u64)> {
    let output = Command::new("ps")
        .args(["-o", "cputime=,rss=", "-p", &pid.to_string()])
        .output()
        .context("running ps")?;
    if !output.status.success() {
        bail!("pid {pid} not found");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split_whitespace();
    let cputime = fields.next().context("ps output missing cputime")?;
    let rss: u64 = fields
        .next()
        .context("ps output missing rss")?
        .parse()
        .context("parsing rss")?;
    Ok((parse_cputime(cputime)?, rss))
}

/// Parses `ps` cputime (`[[HH:]MM:]SS.ss` or `DD-HH:MM:SS`) to seconds.
fn parse_cputime(text: &str) -> Result<f64> {
    let (days, rest) = match text.split_once('-') {
        Some((d, rest)) => (d.parse::<f64>().context("parsing cputime days")?, rest),
        None => (0.0, text),
    };
    let mut seconds: f64 = 0.0;
    for part in rest.split(':') {
        seconds = seconds.mul_add(60.0, part.parse::<f64>().context("parsing cputime field")?);
    }
    Ok(days.mul_add(86_400.0, seconds))
}

#[cfg(test)]
mod tests {
    use super::{ProcessSample, format_report, is_vz_xpc_comm, parse_cputime, parse_pid_list};

    #[test]
    fn parses_common_cputime_forms() {
        assert!((parse_cputime("0:01.23").unwrap() - 1.23).abs() < 1e-9);
        assert!((parse_cputime("2:03:04").unwrap() - 7384.0).abs() < 1e-9);
        assert!((parse_cputime("1-00:00:01").unwrap() - 86_401.0).abs() < 1e-9);
    }

    #[test]
    fn identifies_vz_xpc_children() {
        assert_eq!(parse_pid_list(""), Vec::<u32>::new());
        assert_eq!(parse_pid_list("62702\n 62705 \n"), vec![62702, 62705]);
        assert!(is_vz_xpc_comm(
            "/System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices/com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS/com.apple.Virtualization.VirtualMachine"
        ));
        assert!(is_vz_xpc_comm("com.apple.Virtualization.VirtualMachine"));
        assert!(!is_vz_xpc_comm("/sbin/mount_nfs"));
    }

    #[test]
    fn formats_daemon_only_and_vz_xpc_reports() {
        let hv = ProcessSample {
            pid: 60721,
            cpu_percent: 0.633,
            rss_mb: 697.5,
        };
        assert_eq!(
            format_report(hv, &[], 60.0),
            vec![
                "[idle] pid=60721 window=60s cpu=0.633% rss=697.5MB",
                "[idle] targets: cpu <0.05% [MISS], rss <150MB [MISS]",
            ]
        );
        let vz = ProcessSample {
            pid: 62608,
            cpu_percent: 0.040,
            rss_mb: 42.1,
        };
        let xpc = [ProcessSample {
            pid: 62702,
            cpu_percent: 0.310,
            rss_mb: 724.4,
        }];
        assert_eq!(
            format_report(vz, &xpc, 60.0),
            vec![
                "[idle] pid=62608 window=60s cpu=0.040% rss=42.1MB (daemon-only)",
                "[idle] vz-xpc pid=62702 window=60s cpu=0.310% rss=724.4MB",
                "[idle] total window=60s cpu=0.350% rss=766.5MB (daemon + 1 vz-xpc)",
                "[idle] targets: cpu <0.05% [MISS], rss <150MB [MISS] (total; daemon-only: cpu [OK], rss [OK])",
            ]
        );
    }
}

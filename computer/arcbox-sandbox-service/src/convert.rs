//! Conversions between `arcbox-computer-runtime` native types and
//! `sandbox.v1` protos, plus the shared id-ordered pagination helper.

use arcbox_computer_runtime::file_proto;
use arcbox_computer_runtime::template_catalog::{
    ReadyProbeSpec, TemplateDefaultsSpec, TemplateEntry,
};
use arcbox_computer_runtime::{
    CheckpointInfo, CheckpointSummary, ComputerEvent, ComputerInfo, ComputerNetworkSpec,
    ComputerState, ComputerSummary, ExecutionChannel, ExecutionSnapshot, ExitStatus, IdleAction,
    StdinState,
};
use arcbox_connect::sandbox_v1;
use buffa_types::google::protobuf::Timestamp;
use chrono::{DateTime, Utc};

/// Server default when a list request leaves `page_size` at 0.
const DEFAULT_PAGE_SIZE: u32 = 100;
/// Hard cap on a single page.
const MAX_PAGE_SIZE: u32 = 1000;

pub fn timestamp(dt: DateTime<Utc>) -> Timestamp {
    Timestamp {
        seconds: dt.timestamp(),
        // Sub-second nanos are < 2e9 even on leap seconds; i32 holds them.
        nanos: i32::try_from(dt.timestamp_subsec_nanos()).unwrap_or(0),
        ..Default::default()
    }
}

pub fn timestamp_from_rfc3339(s: &str) -> Option<Timestamp> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| timestamp(dt.with_timezone(&Utc)))
}

pub fn timestamp_from_unix_nanos(ns: i64) -> Timestamp {
    Timestamp {
        seconds: ns.div_euclid(1_000_000_000),
        // rem_euclid of 1e9 is always in [0, 1e9), which fits i32.
        nanos: i32::try_from(ns.rem_euclid(1_000_000_000)).expect("nanos below 1e9"),
        ..Default::default()
    }
}

pub fn exit_status_to_proto(status: ExitStatus) -> sandbox_v1::ExitStatus {
    let status = match status {
        ExitStatus::Code(code) => sandbox_v1::exit_status::Status::Code(code),
        ExitStatus::Signaled(signal) => sandbox_v1::exit_status::Status::Signal(signal),
    };
    sandbox_v1::ExitStatus {
        status: Some(status),
        ..Default::default()
    }
}

pub fn stdin_to_proto(state: StdinState) -> sandbox_v1::StdinStatus {
    sandbox_v1::StdinStatus {
        bytes_written: state.bytes_written,
        closed: state.closed,
        ..Default::default()
    }
}

pub fn execution_to_proto(snap: &ExecutionSnapshot) -> sandbox_v1::Execution {
    let state = if snap.is_running() {
        sandbox_v1::ExecutionState::Running
    } else {
        sandbox_v1::ExecutionState::Exited
    };
    sandbox_v1::Execution {
        id: snap.id.clone(),
        sandbox_id: snap.sandbox_id.clone(),
        state: state.into(),
        tty: snap.tty,
        started_at: timestamp(snap.started_at).into(),
        exited_at: snap.exited_at.map(timestamp).into(),
        exit_status: snap.exit_status.map(exit_status_to_proto).into(),
        error: snap.error.clone().unwrap_or_default(),
        stdout_len: snap.stdout_len,
        stderr_len: snap.stderr_len,
        stdin: stdin_to_proto(snap.stdin).into(),
        ..Default::default()
    }
}

/// Map a file-channel kind string onto the wire enum.
fn file_kind_to_proto(kind: &str) -> sandbox_v1::FileKind {
    match kind {
        file_proto::KIND_FILE => sandbox_v1::FileKind::File,
        file_proto::KIND_DIR => sandbox_v1::FileKind::Directory,
        file_proto::KIND_SYMLINK => sandbox_v1::FileKind::Symlink,
        file_proto::KIND_OTHER => sandbox_v1::FileKind::Other,
        _ => sandbox_v1::FileKind::Unspecified,
    }
}

pub fn file_stat_to_proto(dto: &file_proto::FileStatDto) -> sandbox_v1::FileStat {
    sandbox_v1::FileStat {
        name: dto.name.clone(),
        kind: file_kind_to_proto(&dto.kind).into(),
        size: dto.size,
        mode: dto.mode,
        modified_at: Timestamp {
            seconds: dto.mtime_secs,
            // Sub-second nanos are < 1e9; i32 holds them.
            nanos: i32::try_from(dto.mtime_nanos).unwrap_or(0),
            ..Default::default()
        }
        .into(),
        uid: dto.uid,
        gid: dto.gid,
        symlink_target: dto.symlink_target.clone(),
        ..Default::default()
    }
}

pub fn fs_event_to_proto(dto: file_proto::FsEventDto) -> sandbox_v1::FsEvent {
    let kind = match dto.kind.as_str() {
        file_proto::EVENT_CREATED => sandbox_v1::FsEventKind::Created,
        file_proto::EVENT_MODIFIED => sandbox_v1::FsEventKind::Modified,
        file_proto::EVENT_REMOVED => sandbox_v1::FsEventKind::Removed,
        file_proto::EVENT_RENAMED => sandbox_v1::FsEventKind::Renamed,
        _ => sandbox_v1::FsEventKind::Unspecified,
    };
    sandbox_v1::FsEvent {
        kind: kind.into(),
        path: dto.path,
        renamed_to: dto.renamed_to,
        ..Default::default()
    }
}

/// Map a vm-level output channel to the wire channel. TTY executions carry
/// the merged PTY stream on the vm-level stdout channel.
pub fn channel_to_proto(channel: ExecutionChannel, tty: bool) -> sandbox_v1::StdioChannel {
    match (channel, tty) {
        (ExecutionChannel::Stdout, true) => sandbox_v1::StdioChannel::Pty,
        (ExecutionChannel::Stdout, false) => sandbox_v1::StdioChannel::Stdout,
        (ExecutionChannel::Stderr, _) => sandbox_v1::StdioChannel::Stderr,
    }
}

pub fn state_to_proto(state: ComputerState) -> sandbox_v1::SandboxState {
    match state {
        ComputerState::Starting => sandbox_v1::SandboxState::Starting,
        ComputerState::Ready => sandbox_v1::SandboxState::Ready,
        ComputerState::Running => sandbox_v1::SandboxState::Running,
        ComputerState::Stopping => sandbox_v1::SandboxState::Stopping,
        ComputerState::Stopped => sandbox_v1::SandboxState::Stopped,
        ComputerState::Failed => sandbox_v1::SandboxState::Failed,
        ComputerState::Pausing => sandbox_v1::SandboxState::Pausing,
        ComputerState::Paused => sandbox_v1::SandboxState::Paused,
    }
}

/// Map a wire state filter onto the manager's string filter
/// (`UNSPECIFIED` = no filter).
pub fn state_filter(state: sandbox_v1::SandboxState) -> Option<&'static str> {
    match state {
        sandbox_v1::SandboxState::Unspecified => None,
        sandbox_v1::SandboxState::Starting => Some("starting"),
        sandbox_v1::SandboxState::Ready => Some("ready"),
        sandbox_v1::SandboxState::Running => Some("running"),
        sandbox_v1::SandboxState::Stopping => Some("stopping"),
        sandbox_v1::SandboxState::Stopped => Some("stopped"),
        sandbox_v1::SandboxState::Failed => Some("failed"),
        sandbox_v1::SandboxState::Pausing => Some("pausing"),
        sandbox_v1::SandboxState::Paused => Some("paused"),
    }
}

/// Map a manager event action onto the wire event kind.
pub fn event_kind(action: &str) -> sandbox_v1::SandboxEventKind {
    match action {
        "created" => sandbox_v1::SandboxEventKind::Created,
        "ready" => sandbox_v1::SandboxEventKind::Ready,
        "running" => sandbox_v1::SandboxEventKind::Running,
        "idle" => sandbox_v1::SandboxEventKind::Idle,
        "stopping" => sandbox_v1::SandboxEventKind::Stopping,
        "stopped" => sandbox_v1::SandboxEventKind::Stopped,
        "failed" => sandbox_v1::SandboxEventKind::Failed,
        "removed" => sandbox_v1::SandboxEventKind::Removed,
        "pausing" => sandbox_v1::SandboxEventKind::Pausing,
        "paused" => sandbox_v1::SandboxEventKind::Paused,
        "resumed" => sandbox_v1::SandboxEventKind::Resumed,
        _ => sandbox_v1::SandboxEventKind::Unspecified,
    }
}

pub fn vm_event_to_proto(e: ComputerEvent) -> sandbox_v1::SandboxEvent {
    sandbox_v1::SandboxEvent {
        sandbox_id: e.sandbox_id,
        kind: event_kind(&e.action).into(),
        time: timestamp_from_unix_nanos(e.timestamp_ns).into(),
        attributes: e.attributes.into_iter().collect(),
        sequence: e.sequence,
        ..Default::default()
    }
}

pub fn info_to_proto(info: ComputerInfo) -> sandbox_v1::SandboxInfo {
    // The host TAP name is deliberately not exposed (CORE-54): it is a host
    // interface a tenant can neither see nor use.
    let network = info.network.map(|n| sandbox_v1::SandboxNetwork {
        ip_address: n.ip_address,
        gateway: n.gateway,
        ..Default::default()
    });
    sandbox_v1::SandboxInfo {
        id: info.id,
        state: state_to_proto(info.state).into(),
        labels: info.labels.into_iter().collect(),
        limits: sandbox_v1::ResourceLimits {
            vcpus: info.vcpus,
            memory_mib: info.memory_mib,
            ..Default::default()
        }
        .into(),
        network: network.into(),
        created_at: timestamp(info.created_at).into(),
        ready_at: info.ready_at.map(timestamp).into(),
        last_exited_at: info.last_exited_at.map(timestamp).into(),
        last_exit_status: info.last_exit_status.map(exit_status_to_proto).into(),
        error: info.error.unwrap_or_default(),
        paused_at: info.paused_at.map(timestamp).into(),
        storage_bytes: info.storage_bytes,
        ttl_deadline: info.ttl_deadline.map(timestamp).into(),
        idle_timeout_seconds: info.idle_timeout_seconds,
        on_idle: idle_action_to_proto(info.on_idle).into(),
        ..Default::default()
    }
}

/// Map the manager's effective idle policy onto the wire enum.
pub fn idle_action_to_proto(action: IdleAction) -> sandbox_v1::IdleAction {
    match action {
        IdleAction::Kill => sandbox_v1::IdleAction::Kill,
        IdleAction::Pause => sandbox_v1::IdleAction::Pause,
    }
}

pub fn summary_to_proto(s: ComputerSummary) -> sandbox_v1::SandboxSummary {
    sandbox_v1::SandboxSummary {
        id: s.id,
        state: state_to_proto(s.state).into(),
        labels: s.labels.into_iter().collect(),
        ip_address: s.ip_address,
        created_at: timestamp(s.created_at).into(),
        paused_at: s.paused_at.map(timestamp).into(),
        storage_bytes: s.storage_bytes,
        ..Default::default()
    }
}

// Snapshots are identified by id on the wire; their on-disk directory is a
// host path and stays inside the guest (CORE-54).

pub fn checkpoint_to_proto(info: CheckpointInfo) -> sandbox_v1::CheckpointResponse {
    sandbox_v1::CheckpointResponse {
        snapshot_id: info.snapshot_id,
        created_at: timestamp_from_rfc3339(&info.created_at).into(),
        ..Default::default()
    }
}

pub fn checkpoint_summary_to_proto(s: CheckpointSummary) -> sandbox_v1::SnapshotSummary {
    sandbox_v1::SnapshotSummary {
        id: s.id,
        sandbox_id: s.sandbox_id,
        name: s.name,
        labels: s.labels.into_iter().collect(),
        created_at: timestamp_from_rfc3339(&s.created_at).into(),
        ..Default::default()
    }
}

// Template catalog entries cross the wire as `Template` messages; the
// guest-absolute rootfs path is the documented `rootfs_ref` cache reference.

pub fn template_to_proto(
    name: &str,
    entry: &TemplateEntry,
    network: Option<&ComputerNetworkSpec>,
) -> sandbox_v1::Template {
    sandbox_v1::Template {
        name: name.to_owned(),
        version: entry.version.clone(),
        digest: entry.digest.clone(),
        rootfs_ref: entry.rootfs_path.clone(),
        warm_snapshot_id: entry
            .warm
            .as_ref()
            .map(|w| w.snapshot_id.clone())
            .unwrap_or_default(),
        defaults: template_defaults_to_proto(&entry.defaults, network).into(),
        created_at: timestamp(entry.created_at).into(),
        labels: entry.labels.clone().into_iter().collect(),
        size_bytes: entry.size_bytes,
        ..Default::default()
    }
}

/// Decode + validate `NetworkSpec` (`allow_host_ports` in `1..=65535`, deduplicated).
pub fn network_spec_from_proto(
    pb: &sandbox_v1::NetworkSpec,
) -> Result<ComputerNetworkSpec, crate::error::SandboxError> {
    use crate::error::SandboxError;
    let mut allow_host_ports = std::collections::BTreeSet::new();
    for &port in &pb.allow_host_ports {
        let port = u16::try_from(port)
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| {
                SandboxError::InvalidArgument(format!(
                    "allow_host_ports entry {port} is out of range (1-65535)"
                ))
            })?;
        allow_host_ports.insert(port);
    }
    let mode = match pb.mode.as_known().unwrap_or_default() {
        sandbox_v1::NetworkMode::None => "none",
        sandbox_v1::NetworkMode::Enabled | sandbox_v1::NetworkMode::Unspecified => "tap",
    };
    if mode == "none" && (pb.allow_host || !allow_host_ports.is_empty() || pb.allow_local_network) {
        return Err(SandboxError::InvalidArgument(
            "network mode NONE cannot be combined with allow_host, allow_host_ports, or allow_local_network".into(),
        ));
    }
    Ok(ComputerNetworkSpec {
        mode: mode.to_owned(),
        allow_host_ports,
        allow_host: pb.allow_host,
        allow_local_network: pb.allow_local_network,
    })
}

/// Encode [`ComputerNetworkSpec`] onto the wire `NetworkSpec` with sorted ports.
pub fn network_spec_to_proto(spec: &ComputerNetworkSpec) -> sandbox_v1::NetworkSpec {
    let mode = if spec.mode == "none" {
        sandbox_v1::NetworkMode::None
    } else {
        sandbox_v1::NetworkMode::Enabled
    };
    sandbox_v1::NetworkSpec {
        mode: mode.into(),
        allow_host_ports: spec
            .allow_host_ports
            .iter()
            .copied()
            .map(u32::from)
            .collect(),
        allow_host: spec.allow_host,
        allow_local_network: spec.allow_local_network,
        ..Default::default()
    }
}

/// Maximum ready-probe timeout accepted at Build time (matches the
/// WaitForPort cap).
const MAX_READY_PROBE_TIMEOUT_SECS: u32 = 600;

pub fn template_defaults_with_network_from_proto(
    pb: &sandbox_v1::TemplateDefaults,
) -> Result<(TemplateDefaultsSpec, Option<ComputerNetworkSpec>), crate::error::SandboxError> {
    let defaults = template_defaults_from_proto(pb)?;
    let network = pb
        .network
        .as_option()
        .map(network_spec_from_proto)
        .transpose()?;
    Ok((defaults, network))
}
pub fn template_defaults_from_proto(
    pb: &sandbox_v1::TemplateDefaults,
) -> Result<TemplateDefaultsSpec, crate::error::SandboxError> {
    use crate::error::SandboxError;
    for port in &pb.exposed_ports {
        if *port == 0 || *port > u32::from(u16::MAX) {
            return Err(SandboxError::InvalidArgument(format!(
                "exposed_ports entry {port} is out of range (1-65535)"
            )));
        }
    }
    Ok(TemplateDefaultsSpec {
        vcpus: pb.limits.vcpus,
        memory_mib: pb.limits.memory_mib,
        cmd: pb.cmd.clone(),
        env: pb.env.clone().into_iter().collect(),
        exposed_ports: pb.exposed_ports.clone(),
        ready_probe: pb
            .ready_probe
            .as_option()
            .map(ready_probe_from_proto)
            .transpose()?,
    })
}

fn ready_probe_from_proto(
    pb: &sandbox_v1::ReadyProbe,
) -> Result<ReadyProbeSpec, crate::error::SandboxError> {
    use crate::error::SandboxError;
    use sandbox_v1::ready_probe::Probe;
    if pb.timeout_seconds > MAX_READY_PROBE_TIMEOUT_SECS {
        return Err(SandboxError::InvalidArgument(format!(
            "ready_probe timeout_seconds {} exceeds the {MAX_READY_PROBE_TIMEOUT_SECS}s cap",
            pb.timeout_seconds
        )));
    }
    match pb.probe.as_ref() {
        Some(Probe::Port(port)) => {
            let port = u16::try_from(*port)
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| {
                    SandboxError::InvalidArgument(format!(
                        "ready_probe port {port} is out of range (1-65535)"
                    ))
                })?;
            Ok(ReadyProbeSpec::Port {
                port,
                timeout_seconds: pb.timeout_seconds,
            })
        }
        Some(Probe::Command(command)) => {
            if command.cmd.is_empty() {
                return Err(SandboxError::InvalidArgument(
                    "ready_probe command must not be empty".into(),
                ));
            }
            Ok(ReadyProbeSpec::Command {
                cmd: command.cmd.clone(),
                timeout_seconds: pb.timeout_seconds,
            })
        }
        None => Err(SandboxError::InvalidArgument(
            "ready_probe requires a port or a command".into(),
        )),
    }
}

fn template_defaults_to_proto(
    spec: &TemplateDefaultsSpec,
    network: Option<&ComputerNetworkSpec>,
) -> Option<sandbox_v1::TemplateDefaults> {
    if *spec == TemplateDefaultsSpec::default() && network.is_none() {
        return None;
    }
    let limits = (spec.vcpus != 0 || spec.memory_mib != 0).then(|| sandbox_v1::ResourceLimits {
        vcpus: spec.vcpus,
        memory_mib: spec.memory_mib,
        ..Default::default()
    });
    Some(sandbox_v1::TemplateDefaults {
        limits: limits.into(),
        cmd: spec.cmd.clone(),
        env: spec.env.clone().into_iter().collect(),
        exposed_ports: spec.exposed_ports.clone(),
        ready_probe: spec.ready_probe.as_ref().map(ready_probe_to_proto).into(),
        network: network.map(network_spec_to_proto).into(),
        ..Default::default()
    })
}

fn ready_probe_to_proto(spec: &ReadyProbeSpec) -> sandbox_v1::ReadyProbe {
    use sandbox_v1::ready_probe::Probe;
    let (probe, timeout_seconds) = match spec {
        ReadyProbeSpec::Port {
            port,
            timeout_seconds,
        } => (Probe::Port(u32::from(*port)), *timeout_seconds),
        ReadyProbeSpec::Command {
            cmd,
            timeout_seconds,
        } => (
            Probe::Command(Box::new(sandbox_v1::CommandProbe {
                cmd: cmd.clone(),
                ..Default::default()
            })),
            *timeout_seconds,
        ),
    };
    sandbox_v1::ReadyProbe {
        timeout_seconds,
        probe: Some(probe),
        ..Default::default()
    }
}

/// Deterministic id-ordered pagination over an in-memory listing.
///
/// The continuation token is the last id of the previous page; entries with
/// ids at or below it are skipped, so a concurrent insert or delete shifts
/// nothing already returned.
pub fn paginate<T>(
    mut items: Vec<T>,
    id_of: impl Fn(&T) -> &str,
    page_size: u32,
    page_token: &str,
) -> (Vec<T>, String) {
    items.sort_by(|a, b| id_of(a).cmp(id_of(b)));
    let size = if page_size == 0 {
        DEFAULT_PAGE_SIZE
    } else {
        page_size.min(MAX_PAGE_SIZE)
    } as usize;
    let start = if page_token.is_empty() {
        0
    } else {
        items.partition_point(|it| id_of(it) <= page_token)
    };
    let has_more = items.len() > start.saturating_add(size);
    let page: Vec<T> = items.into_iter().skip(start).take(size).collect();
    let next = if has_more {
        page.last()
            .map(|it| id_of(it).to_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    (page, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginate_orders_by_id_and_chains_tokens() {
        let items = vec!["c", "a", "d", "b", "e"];
        let (page1, token1) = paginate(items.clone(), |s| s, 2, "");
        assert_eq!(page1, vec!["a", "b"]);
        assert_eq!(token1, "b");

        let (page2, token2) = paginate(items.clone(), |s| s, 2, &token1);
        assert_eq!(page2, vec!["c", "d"]);
        assert_eq!(token2, "d");

        // Final page: partial, empty token.
        let (page3, token3) = paginate(items, |s| s, 2, &token2);
        assert_eq!(page3, vec!["e"]);
        assert_eq!(token3, "");
    }

    #[test]
    fn paginate_exact_boundary_has_no_next_token() {
        let items = vec!["a", "b"];
        let (page, token) = paginate(items, |s| s, 2, "");
        assert_eq!(page, vec!["a", "b"]);
        assert_eq!(token, "");
    }

    #[test]
    fn paginate_defaults_and_caps_page_size() {
        let items: Vec<String> = (0..250).map(|i| format!("{i:04}")).collect();
        let (page, token) = paginate(items.clone(), |s| s, 0, "");
        assert_eq!(page.len(), 100);
        assert_ne!(token, "");

        let (page, _) = paginate(items, |s| s, 5000, "");
        assert_eq!(page.len(), 250);
    }

    #[test]
    fn unix_nanos_round_to_timestamp() {
        let ts = timestamp_from_unix_nanos(1_700_000_001_500_000_000);
        assert_eq!(ts.seconds, 1_700_000_001);
        assert_eq!(ts.nanos, 500_000_000);
        // Negative nanos (pre-epoch) still yield canonical non-negative nanos.
        let ts = timestamp_from_unix_nanos(-1_500_000_000);
        assert_eq!(ts.seconds, -2);
        assert_eq!(ts.nanos, 500_000_000);
    }

    #[test]
    fn rfc3339_parses_to_timestamp() {
        let ts = timestamp_from_rfc3339("2026-08-01T00:00:00Z").unwrap();
        assert!(ts.seconds > 1_700_000_000);
        assert!(timestamp_from_rfc3339("not a date").is_none());
    }

    #[test]
    fn network_spec_validates_port_range_deduplicates_and_round_trips() {
        for bad_port in [0u32, 65_536, u32::MAX] {
            let pb = sandbox_v1::NetworkSpec {
                mode: sandbox_v1::NetworkMode::Enabled.into(),
                allow_host_ports: vec![8080, bad_port],
                ..Default::default()
            };
            assert!(
                matches!(
                    network_spec_from_proto(&pb),
                    Err(crate::error::SandboxError::InvalidArgument(_))
                ),
                "port {bad_port} must be rejected with InvalidArgument"
            );
        }

        let pb = sandbox_v1::NetworkSpec {
            mode: sandbox_v1::NetworkMode::Unspecified.into(),
            allow_host_ports: vec![8080, 1, 65_535, 8080],
            allow_host: true,
            allow_local_network: true,
            ..Default::default()
        };
        let spec = network_spec_from_proto(&pb).unwrap();
        assert_eq!(spec.mode, "tap");
        assert_eq!(
            spec.allow_host_ports.iter().copied().collect::<Vec<_>>(),
            vec![1, 8080, 65_535]
        );
        assert!(spec.allow_host);
        assert!(spec.allow_local_network);

        let round_trip = network_spec_to_proto(&spec);
        assert_eq!(
            round_trip.mode.as_known(),
            Some(sandbox_v1::NetworkMode::Enabled)
        );
        assert_eq!(round_trip.allow_host_ports, vec![1, 8080, 65_535]);
        assert!(round_trip.allow_host);
        assert!(round_trip.allow_local_network);

        let none_spec = network_spec_from_proto(&sandbox_v1::NetworkSpec {
            mode: sandbox_v1::NetworkMode::None.into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(none_spec.mode, "none");
        assert_eq!(
            none_spec.egress_policy(),
            arcbox_computer_runtime::SandboxEgressPolicy::Disabled
        );

        for contradictory in [
            sandbox_v1::NetworkSpec {
                mode: sandbox_v1::NetworkMode::None.into(),
                allow_host: true,
                ..Default::default()
            },
            sandbox_v1::NetworkSpec {
                mode: sandbox_v1::NetworkMode::None.into(),
                allow_host_ports: vec![8080],
                ..Default::default()
            },
            sandbox_v1::NetworkSpec {
                mode: sandbox_v1::NetworkMode::None.into(),
                allow_local_network: true,
                ..Default::default()
            },
        ] {
            assert!(matches!(
                network_spec_from_proto(&contradictory),
                Err(crate::error::SandboxError::InvalidArgument(_))
            ));
            let defaults_pb = sandbox_v1::TemplateDefaults {
                network: Some(contradictory).into(),
                ..Default::default()
            };
            assert!(matches!(
                template_defaults_with_network_from_proto(&defaults_pb),
                Err(crate::error::SandboxError::InvalidArgument(_))
            ));
        }

        for contradictory_domain in [
            ComputerNetworkSpec {
                mode: "none".into(),
                allow_host: true,
                ..Default::default()
            },
            ComputerNetworkSpec {
                mode: "none".into(),
                allow_host_ports: std::collections::BTreeSet::from([8080]),
                ..Default::default()
            },
            ComputerNetworkSpec {
                mode: "none".into(),
                allow_local_network: true,
                ..Default::default()
            },
        ] {
            assert!(matches!(
                contradictory_domain.validate(),
                Err(arcbox_computer_runtime::ComputerError::Config(_))
            ));
        }
    }
}

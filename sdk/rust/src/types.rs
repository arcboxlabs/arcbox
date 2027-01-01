//! Hand-written public shapes and their wire mappings.
//!
//! Generated types never appear in a public signature — these DTOs are
//! mapped from the wire messages at the transport boundary, the same
//! rule the TypeScript and Python SDKs follow.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arcbox_connect::sandbox_v1 as pb;
use buffa_types::google::protobuf::Timestamp;

use crate::error::{Error, ErrorKind, Result};

/// Lifecycle state of a sandbox. See `sandbox.proto` for the state
/// machine. `Unknown` covers wire values this SDK predates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxState {
    Unknown,
    Starting,
    Ready,
    Running,
    Stopping,
    Stopped,
    Failed,
    Pausing,
    Paused,
}

/// What the daemon does when the idle timeout expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdlePolicy {
    Kill,
    Pause,
}

/// Full sandbox state, always fetched fresh — never a cached mirror.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SandboxInfo {
    pub id: String,
    pub state: SandboxState,
    pub labels: BTreeMap<String, String>,
    /// Template reference the sandbox was created from (`""` = built-in
    /// minimal).
    pub template: String,
    /// Effective vCPU count, when reported.
    pub vcpus: Option<u32>,
    /// Effective memory in MiB, when reported.
    pub memory_mib: Option<u64>,
    pub ip_address: Option<String>,
    pub created_at: Option<SystemTime>,
    pub ready_at: Option<SystemTime>,
    pub paused_at: Option<SystemTime>,
    pub failed_at: Option<SystemTime>,
    /// Failure reason; set exactly when the state is [`SandboxState::Failed`].
    pub error: Option<String>,
    /// When the hard maximum lifetime fires (unset = no limit).
    pub ttl_deadline: Option<SystemTime>,
    /// Idle window (unset = no idle detection).
    pub idle_timeout: Option<Duration>,
    /// Action applied when the idle timeout expires (unset = daemon default).
    pub on_idle: Option<IdlePolicy>,
    /// On-disk footprint of retained state, in every lifecycle state: the
    /// COW disk overlay while running, plus the pause checkpoint while
    /// paused. Paused sandboxes keep paying this until resumed or removed.
    pub storage_bytes: u64,
}

/// One row of a sandbox listing.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SandboxSummary {
    pub id: String,
    pub state: SandboxState,
    pub labels: BTreeMap<String, String>,
    pub ip_address: Option<String>,
    pub created_at: Option<SystemTime>,
    pub ready_at: Option<SystemTime>,
    pub paused_at: Option<SystemTime>,
    pub failed_at: Option<SystemTime>,
    /// On-disk footprint of retained state; see
    /// [`SandboxInfo::storage_bytes`], with which a listing agrees.
    pub storage_bytes: u64,
}

/// Nested-virtualization support on this host.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NestedVirtCapability {
    /// True when sandboxes can run (M3+ hardware, VZ backend).
    pub supported: bool,
    /// The daemon's authoritative reason, when unsupported.
    pub reason: Option<String>,
}

/// Where a sandbox runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunLocation {
    /// A VM of its own on the macOS host, under VZ or HV.
    Host,
    /// A Firecracker microVM nested inside the System VM.
    Nested,
}

/// Sandbox network mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkMode {
    /// Networked sandbox with public-internet egress enabled.
    Enabled,
    /// No network device.
    None,
}

/// Outbound network and egress configuration for a sandbox or template default.
///
/// Networked sandboxes allow public-internet egress plus virtual-gateway DHCP
/// and DNS by default while blocking access to the host loopback/gateway and
/// private/link-local address ranges unless explicitly permitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkSpec {
    /// Network mode (`None` leaves it to the daemon default: enabled).
    pub mode: Option<NetworkMode>,
    /// Host loopback TCP/UDP ports (`1..=65535`) explicitly reachable via the
    /// sandbox virtual gateway when `allow_host` is `false`.
    pub allow_host_ports: Vec<u16>,
    /// Allow unrestricted egress to the host loopback via the virtual gateway.
    pub allow_host: bool,
    /// Allow egress to private, link-local, and local-network address ranges.
    pub allow_local_network: bool,
}

impl NetworkSpec {
    /// Empty specification (unset on the wire unless populated).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Explicitly enable sandbox networking.
    #[must_use]
    pub fn enabled() -> Self {
        Self {
            mode: Some(NetworkMode::Enabled),
            ..Self::default()
        }
    }

    /// Disable sandbox networking completely (no network device).
    #[must_use]
    pub fn none() -> Self {
        Self {
            mode: Some(NetworkMode::None),
            ..Self::default()
        }
    }

    /// Set the sandbox network mode.
    #[must_use]
    pub fn with_mode(mut self, mode: NetworkMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Append a single host loopback port (`1..=65535`) reachable via the
    /// virtual gateway.
    #[must_use]
    pub fn allow_host_port(mut self, port: u16) -> Self {
        self.allow_host_ports.push(port);
        self
    }

    /// Replace the list of allowed host loopback ports (`1..=65535`).
    #[must_use]
    pub fn allow_host_ports(mut self, ports: impl IntoIterator<Item = u16>) -> Self {
        self.allow_host_ports = ports.into_iter().collect();
        self
    }

    /// Allow or disallow unrestricted egress to the host loopback.
    #[must_use]
    pub fn allow_host(mut self, allow: bool) -> Self {
        self.allow_host = allow;
        self
    }

    /// Allow or disallow egress to private, link-local, and local-network ranges.
    #[must_use]
    pub fn allow_local_network(mut self, allow: bool) -> Self {
        self.allow_local_network = allow;
        self
    }

    pub(crate) fn is_unset(&self) -> bool {
        self.mode.is_none()
            && self.allow_host_ports.is_empty()
            && !self.allow_host
            && !self.allow_local_network
    }

    pub(crate) fn to_wire(&self, operation: &'static str) -> Result<Option<pb::NetworkSpec>> {
        if self.is_unset() {
            return Ok(None);
        }
        let has_allow_rules =
            self.allow_host || !self.allow_host_ports.is_empty() || self.allow_local_network;
        if self.mode == Some(NetworkMode::None) && has_allow_rules {
            return Err(Error::new(
                ErrorKind::InvalidArgument,
                "network disabled (none) cannot be combined with allow_host, \
                 allow_host_ports, or allow_local_network",
                operation,
            ));
        }
        for &port in &self.allow_host_ports {
            if port == 0 {
                return Err(Error::new(
                    ErrorKind::InvalidArgument,
                    "allow_host_ports entries must be between 1 and 65535",
                    operation,
                ));
            }
        }
        let mode = match self.mode {
            Some(NetworkMode::None) => pb::NetworkMode::NETWORK_MODE_NONE,
            Some(NetworkMode::Enabled) | None => pb::NetworkMode::NETWORK_MODE_ENABLED,
        };
        Ok(Some(pb::NetworkSpec {
            mode: mode.into(),
            allow_host_ports: self
                .allow_host_ports
                .iter()
                .copied()
                .map(u32::from)
                .collect(),
            allow_host: self.allow_host,
            allow_local_network: self.allow_local_network,
            ..Default::default()
        }))
    }
}

/// One catalog template row (one per version; drafts have `version == ""`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TemplateInfo {
    pub name: String,
    /// Published version (`""` = unpublished draft).
    pub version: String,
    /// Content digest pinning this version's artifacts.
    pub digest: String,
    /// Whether the template carries a pre-warmed boot-to-ready snapshot.
    pub warm: bool,
    /// On-disk footprint of the version's artifacts.
    pub size_bytes: u64,
    pub labels: BTreeMap<String, String>,
    pub created_at: Option<SystemTime>,
}

/// What one run location can do, and whether it can right now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LocationCapability {
    pub location: RunLocation,
    /// The driver its sandboxes run under (`"fc"`, `"vz"`, `"hv"`); unset
    /// when unavailable.
    pub backend: Option<String>,
    /// Whether `create` can place a sandbox here.
    pub available: bool,
    /// Why not, when unavailable.
    pub unavailable_reason: Option<String>,
    /// Whether sandboxes here can pause and resume at all.
    pub pause_resume: bool,
    /// Whether a pause could run at the moment of the fetch. A VZ host
    /// refuses while the macOS session is locked, so this changes without
    /// the daemon restarting: re-fetch with `ArcBox::refresh_capabilities`.
    pub pause_available: bool,
    /// Why a pause would be refused now; the same text the refusal carries.
    pub pause_unavailable_reason: Option<String>,
    /// Whether restores claim VMMs started ahead of time.
    pub warm_prespawn: bool,
    /// Whether sandbox ports can be exposed on the host.
    pub port_publishing: bool,
    /// Whether `create` accepts bind mounts here (a sandbox with them can
    /// never pause).
    pub bind_mounts: bool,
}

/// What the daemon can do — the `ArcBox::capabilities` handshake.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Capabilities {
    /// Daemon version string (informational).
    pub daemon_version: String,
    /// Sandbox API protocol level.
    pub protocol: u32,
    /// Append-only named feature flags (e.g. `"pause_resume"`).
    pub features: Vec<String>,
    /// Whether the nested location can run sandboxes on this host.
    pub nested_virt: NestedVirtCapability,
    /// One entry per run location the daemon knows of, available or not.
    /// Empty from a daemon that predates run locations.
    pub locations: Vec<LocationCapability>,
}

/// One checkpointed sandbox image in the snapshot catalog.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Snapshot {
    pub id: String,
    /// The sandbox this snapshot was checkpointed from.
    pub sandbox_id: String,
    /// Human-readable name recorded at checkpoint time.
    pub name: String,
    /// Labels recorded at checkpoint time, filterable in listings.
    pub labels: BTreeMap<String, String>,
    pub created_at: Option<SystemTime>,
}

/// Kind of a sandbox lifecycle event. `Unknown` covers wire values
/// this SDK predates. `Idle` fires when an execution exits and the
/// sandbox returns to ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxEventKind {
    Created,
    Ready,
    Running,
    Idle,
    Stopping,
    Stopped,
    Failed,
    Removed,
    Pausing,
    Paused,
    Resumed,
    Unknown,
}

/// One sandbox lifecycle event, as delivered by `Sandbox::events`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SandboxEvent {
    pub sandbox_id: String,
    pub kind: SandboxEventKind,
    /// When it happened (daemon clock).
    pub time: Option<SystemTime>,
    /// Per-kind context: `exit_code`/`signal` on `Idle`, `error` on
    /// `Failed`, `reason` on `Pausing`/`Resumed`.
    pub attributes: BTreeMap<String, String>,
    /// Monotonic sequence number: 1-based, global across all sandboxes
    /// of the emitting daemon, and stamped before the per-sandbox filter
    /// `Sandbox::events` subscribes with. On that stream a gap is
    /// therefore inconclusive — other sandboxes' events consumed numbers
    /// too — while contiguous sequences prove nothing for this sandbox
    /// was missed, and a sequence running backwards reveals a daemon
    /// restart. When in doubt, re-derive state from `Sandbox::info`.
    /// `0` means the daemon predates sequencing.
    pub sequence: u64,
}

/// One knob of a lifecycle update: leave it, clear it to the daemon
/// default, or set a value. [`Update::Unchanged`] is the `Default`, so
/// struct-update syntax touches only the knobs it names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Update<T> {
    /// Leave the knob as it is.
    #[default]
    Unchanged,
    /// Restore the daemon default (no TTL / no idle detection / the
    /// default idle action).
    Clear,
    /// Replace the knob with this value.
    Set(T),
}

/// A lifecycle-deadline update for `Sandbox::set_lifecycle`. Each knob
/// is tri-state — see [`Update`].
#[derive(Debug, Clone, Copy, Default)]
pub struct LifecycleUpdate {
    /// Replace the hard maximum lifetime: expire this long from NOW —
    /// setting it repeatedly keeps a busy sandbox alive.
    pub ttl: Update<Duration>,
    /// Replace the idle window, re-arming a live timer.
    pub idle_timeout: Update<Duration>,
    /// Replace what the daemon does when the idle timeout expires.
    pub on_idle: Update<IdlePolicy>,
}

pub fn state_from_wire(state: buffa::EnumValue<pb::SandboxState>) -> SandboxState {
    match state.as_known() {
        Some(pb::SandboxState::SANDBOX_STATE_STARTING) => SandboxState::Starting,
        Some(pb::SandboxState::SANDBOX_STATE_READY) => SandboxState::Ready,
        Some(pb::SandboxState::SANDBOX_STATE_RUNNING) => SandboxState::Running,
        Some(pb::SandboxState::SANDBOX_STATE_STOPPING) => SandboxState::Stopping,
        Some(pb::SandboxState::SANDBOX_STATE_STOPPED) => SandboxState::Stopped,
        Some(pb::SandboxState::SANDBOX_STATE_FAILED) => SandboxState::Failed,
        Some(pb::SandboxState::SANDBOX_STATE_PAUSING) => SandboxState::Pausing,
        Some(pb::SandboxState::SANDBOX_STATE_PAUSED) => SandboxState::Paused,
        Some(pb::SandboxState::SANDBOX_STATE_UNSPECIFIED) | None => SandboxState::Unknown,
    }
}

pub fn state_to_wire(state: SandboxState) -> pb::SandboxState {
    match state {
        SandboxState::Starting => pb::SandboxState::SANDBOX_STATE_STARTING,
        SandboxState::Ready => pb::SandboxState::SANDBOX_STATE_READY,
        SandboxState::Running => pb::SandboxState::SANDBOX_STATE_RUNNING,
        SandboxState::Stopping => pb::SandboxState::SANDBOX_STATE_STOPPING,
        SandboxState::Stopped => pb::SandboxState::SANDBOX_STATE_STOPPED,
        SandboxState::Failed => pb::SandboxState::SANDBOX_STATE_FAILED,
        SandboxState::Pausing => pb::SandboxState::SANDBOX_STATE_PAUSING,
        SandboxState::Paused => pb::SandboxState::SANDBOX_STATE_PAUSED,
        SandboxState::Unknown => pb::SandboxState::SANDBOX_STATE_UNSPECIFIED,
    }
}

pub fn idle_action_to_wire(policy: Option<IdlePolicy>) -> pb::IdleAction {
    match policy {
        Some(IdlePolicy::Kill) => pb::IdleAction::IDLE_ACTION_KILL,
        Some(IdlePolicy::Pause) => pb::IdleAction::IDLE_ACTION_PAUSE,
        None => pb::IdleAction::IDLE_ACTION_UNSPECIFIED,
    }
}

/// Whole wire seconds, rounded UP — 0 is the wire's "daemon default"
/// sentinel, so a small positive duration must never truncate to it.
pub fn seconds_to_wire(duration: Option<Duration>) -> u32 {
    match duration {
        None => 0,
        Some(duration) => {
            let whole = duration.as_secs();
            let rounded = if duration.subsec_nanos() > 0 {
                whole.saturating_add(1)
            } else {
                whole
            };
            u32::try_from(rounded).unwrap_or(u32::MAX)
        }
    }
}

pub fn time_from_wire(timestamp: Option<&Timestamp>) -> Option<SystemTime> {
    let timestamp = timestamp?;
    let seconds = u64::try_from(timestamp.seconds).ok()?;
    UNIX_EPOCH.checked_add(Duration::new(seconds, timestamp.nanos.try_into().ok()?))
}

pub fn info_from_wire(info: pb::SandboxInfo) -> SandboxInfo {
    let limits = info.limits.as_option();
    let vcpus = limits
        .map(|limits| limits.vcpus)
        .filter(|&vcpus| vcpus != 0);
    let memory_mib = limits
        .map(|limits| limits.memory_mib)
        .filter(|&mib| mib != 0);
    let idle_timeout = (info.idle_timeout_seconds != 0)
        .then(|| Duration::from_secs(u64::from(info.idle_timeout_seconds)));
    let on_idle = match info.on_idle.as_known() {
        Some(pb::IdleAction::IDLE_ACTION_KILL) => Some(IdlePolicy::Kill),
        Some(pb::IdleAction::IDLE_ACTION_PAUSE) => Some(IdlePolicy::Pause),
        _ => None,
    };
    SandboxInfo {
        id: info.id,
        state: state_from_wire(info.state),
        labels: info.labels.into_iter().collect(),
        template: info.template,
        vcpus,
        memory_mib,
        ip_address: info
            .network
            .as_option()
            .map(|network| network.ip_address.clone())
            .filter(|ip| !ip.is_empty()),
        created_at: time_from_wire(info.created_at.as_option()),
        ready_at: time_from_wire(info.ready_at.as_option()),
        paused_at: time_from_wire(info.paused_at.as_option()),
        failed_at: time_from_wire(info.failed_at.as_option()),
        error: (!info.error.is_empty()).then_some(info.error),
        ttl_deadline: time_from_wire(info.ttl_deadline.as_option()),
        idle_timeout,
        on_idle,
        storage_bytes: info.storage_bytes,
    }
}

pub fn summary_from_wire(summary: pb::SandboxSummary) -> SandboxSummary {
    SandboxSummary {
        id: summary.id,
        state: state_from_wire(summary.state),
        labels: summary.labels.into_iter().collect(),
        ip_address: (!summary.ip_address.is_empty()).then_some(summary.ip_address),
        created_at: time_from_wire(summary.created_at.as_option()),
        ready_at: time_from_wire(summary.ready_at.as_option()),
        paused_at: time_from_wire(summary.paused_at.as_option()),
        failed_at: time_from_wire(summary.failed_at.as_option()),
        storage_bytes: summary.storage_bytes,
    }
}

pub fn run_location_to_wire(location: Option<RunLocation>) -> pb::RunLocation {
    match location {
        Some(RunLocation::Host) => pb::RunLocation::RUN_LOCATION_HOST,
        Some(RunLocation::Nested) => pb::RunLocation::RUN_LOCATION_NESTED,
        None => pb::RunLocation::RUN_LOCATION_UNSPECIFIED,
    }
}

pub fn template_info_from_wire(proto: pb::Template) -> TemplateInfo {
    TemplateInfo {
        name: proto.name,
        version: proto.version,
        digest: proto.digest,
        warm: !proto.warm_snapshot_id.is_empty(),
        size_bytes: proto.size_bytes,
        labels: proto.labels.into_iter().collect(),
        created_at: time_from_wire(proto.created_at.as_option()),
    }
}

/// One location entry; `None` for a location this SDK does not know,
/// which nothing could ask `create` for.
fn location_from_wire(entry: pb::LocationCapability) -> Option<LocationCapability> {
    let location = match entry.location.as_known()? {
        pb::RunLocation::RUN_LOCATION_HOST => RunLocation::Host,
        pb::RunLocation::RUN_LOCATION_NESTED => RunLocation::Nested,
        pb::RunLocation::RUN_LOCATION_UNSPECIFIED => return None,
    };
    let non_empty = |text: String| (!text.is_empty()).then_some(text);
    Some(LocationCapability {
        location,
        backend: non_empty(entry.backend),
        available: entry.available,
        unavailable_reason: non_empty(entry.unavailable_reason),
        pause_resume: entry.pause_resume,
        pause_available: entry.pause_available,
        pause_unavailable_reason: non_empty(entry.pause_unavailable_reason),
        warm_prespawn: entry.warm_prespawn,
        port_publishing: entry.port_publishing,
        bind_mounts: entry.bind_mounts,
    })
}

pub fn capabilities_from_wire(response: pb::GetCapabilitiesResponse) -> Capabilities {
    let nested = response.nested_virt.as_option();
    Capabilities {
        daemon_version: response.daemon_version,
        protocol: response.protocol,
        features: response.features,
        nested_virt: NestedVirtCapability {
            supported: nested.is_some_and(|nested| nested.supported),
            reason: nested
                .map(|nested| nested.reason.clone())
                .filter(|reason| !reason.is_empty()),
        },
        locations: response
            .locations
            .into_iter()
            .filter_map(location_from_wire)
            .collect(),
    }
}

impl From<pb::SnapshotSummary> for Snapshot {
    fn from(summary: pb::SnapshotSummary) -> Self {
        Self {
            id: summary.id,
            sandbox_id: summary.sandbox_id,
            name: summary.name,
            labels: summary.labels.into_iter().collect(),
            created_at: time_from_wire(summary.created_at.as_option()),
        }
    }
}

impl From<pb::SandboxEvent> for SandboxEvent {
    fn from(event: pb::SandboxEvent) -> Self {
        use pb::SandboxEventKind as Kind;
        let kind = match event.kind.as_known() {
            Some(Kind::SANDBOX_EVENT_KIND_CREATED) => SandboxEventKind::Created,
            Some(Kind::SANDBOX_EVENT_KIND_READY) => SandboxEventKind::Ready,
            Some(Kind::SANDBOX_EVENT_KIND_RUNNING) => SandboxEventKind::Running,
            Some(Kind::SANDBOX_EVENT_KIND_IDLE) => SandboxEventKind::Idle,
            Some(Kind::SANDBOX_EVENT_KIND_STOPPING) => SandboxEventKind::Stopping,
            Some(Kind::SANDBOX_EVENT_KIND_STOPPED) => SandboxEventKind::Stopped,
            Some(Kind::SANDBOX_EVENT_KIND_FAILED) => SandboxEventKind::Failed,
            Some(Kind::SANDBOX_EVENT_KIND_REMOVED) => SandboxEventKind::Removed,
            Some(Kind::SANDBOX_EVENT_KIND_PAUSING) => SandboxEventKind::Pausing,
            Some(Kind::SANDBOX_EVENT_KIND_PAUSED) => SandboxEventKind::Paused,
            Some(Kind::SANDBOX_EVENT_KIND_RESUMED) => SandboxEventKind::Resumed,
            _ => SandboxEventKind::Unknown,
        };
        Self {
            sandbox_id: event.sandbox_id,
            kind,
            time: time_from_wire(event.time.as_option()),
            attributes: event.attributes.into_iter().collect(),
            sequence: event.sequence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_seconds_round_up_never_down_to_the_sentinel() {
        assert_eq!(seconds_to_wire(None), 0);
        assert_eq!(seconds_to_wire(Some(Duration::from_millis(1))), 1);
        assert_eq!(seconds_to_wire(Some(Duration::from_secs(60))), 60);
        assert_eq!(seconds_to_wire(Some(Duration::from_millis(60_500))), 61);
    }

    #[test]
    fn network_spec_validates_conflicts_and_port_bounds() {
        assert!(
            NetworkSpec::new()
                .to_wire("sandbox.create")
                .unwrap()
                .is_none()
        );

        let wire = NetworkSpec::enabled()
            .allow_host_port(8080)
            .allow_local_network(true)
            .to_wire("sandbox.create")
            .unwrap()
            .expect("network spec present");
        assert_eq!(
            wire.mode.as_known(),
            Some(pb::NetworkMode::NETWORK_MODE_ENABLED)
        );
        assert_eq!(wire.allow_host_ports, vec![8080]);
        assert!(!wire.allow_host);
        assert!(wire.allow_local_network);

        let conflict = NetworkSpec::none()
            .allow_host(true)
            .to_wire("sandbox.create")
            .unwrap_err();
        assert_eq!(conflict.kind(), ErrorKind::InvalidArgument);

        let zero_port = NetworkSpec::new()
            .allow_host_port(0)
            .to_wire("sandbox.create")
            .unwrap_err();
        assert_eq!(zero_port.kind(), ErrorKind::InvalidArgument);
    }
}

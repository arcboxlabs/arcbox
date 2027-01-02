//! `ArcBox` runtime.

mod assets;
mod dns_reservations;
mod engine_config;
mod host_network;
#[cfg(target_os = "macos")]
mod host_sandboxes;
#[cfg(target_os = "macos")]
mod inbound_listeners;
mod initialization;
mod kubeconfig;
mod kubernetes_lb;
mod machine_dns;
mod machine_settings;
mod progress;
mod sandbox_host;
mod storage_health;
mod storage_recovery;
mod web_services;

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
pub use host_network::NetworkFixture;
pub use host_network::{
    ContainerChange, ContainerNetwork, HostMutationLease, HostNetworkSnapshot, SnapshotCommit,
    SnapshotCommitSummary,
};
#[cfg(target_os = "macos")]
pub use machine_settings::MachineResources;
pub use progress::InitProgress;
pub use web_services::{CapturedMachineWeb, CapturedWebGuest};

use crate::config::Config;
use crate::container_backend::{DynContainerBackend, create_backend};
use crate::error::{CoreError, Result};
#[cfg(target_os = "macos")]
use crate::macos::MacMachineManager;
use crate::migration::MigrationManager;
use arcbox_connect::v1::{
    ContainerFsPathsResponse, EnsureMachineExportRequest, EnsureMachineExportResponse,
    ImageFsPathsResponse, KubernetesDeleteResponse, KubernetesKubeconfigResponse,
    KubernetesStartResponse, KubernetesStatusResponse, KubernetesStopResponse,
    ReclaimMemoryRequest, ReclaimMemoryResponse, ServiceStatus,
};
use arcbox_dns::{NamePattern, claims::Claim, container::ContainerMetadata, registry::Registry};
use arcbox_engine::event::EventBus;
use arcbox_engine::machine::{MachineManager, MachineState};
use arcbox_engine::vm::VmIncarnation;
use arcbox_engine::vm::{HostNetwork, VmManager};
use arcbox_engine::vm_lifecycle::{
    DEFAULT_MACHINE_NAME, VmLifecycleConfig, VmLifecycleManager, VmLifecycleState,
};
use arcbox_net::NetworkManager;
#[cfg(target_os = "macos")]
use arcbox_net::darwin::inbound_relay::InboundProtocol;
#[cfg(not(target_os = "macos"))]
use arcbox_net::port_forward::{PortForwardRule, PortForwarder};
#[cfg(target_os = "macos")]
use inbound_listeners::Slot as InboundListenerSlot;
use kubeconfig::{host_endpoint, rewrite_kubeconfig};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
#[cfg(not(target_os = "macos"))]
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::sync::{Mutex as TokioMutex, MutexGuard as TokioMutexGuard, RwLock as TokioRwLock};

/// Default guest VM IP address in NAT network (used by PortForwarder fallback).
#[cfg(not(target_os = "macos"))]
const DEFAULT_GUEST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 2);
const HOST_DNS_OWNER: &str = "system:host";

/// The name [`Runtime::get_agent`] takes for the host sandbox location
/// (ADR 0011), where the Sandbox API is otherwise routed by machine. No
/// machine can have it: `$` is not a machine-name character.
pub const HOST_SANDBOX_ROUTE: &str = "$host";

/// What the host sandbox location can do now (`GetCapabilities`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSandboxCapabilities {
    /// The driver its sandboxes run under, `hv` or `vz`.
    pub backend: &'static str,
    /// Whether its sandboxes can pause and resume at all.
    pub pause_resume: bool,
    /// Why a pause cannot run right now, or `None` when one can.
    pub pause_unavailable: Option<String>,
    /// Whether restores claim pre-spawned VMMs.
    pub warm_prespawn: bool,
    /// Whether a sandbox's ports can be published on the host.
    pub port_publishing: bool,
    /// Whether a sandbox can be created with bind mounts.
    pub bind_mounts: bool,
}

/// Smallest memory a System VM may be given, in MiB.
const MIN_SYSTEM_VM_MEMORY_MB: u64 = 512;

/// The host's capacity, the ceiling for a VM's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCapacity {
    /// Logical CPUs.
    pub cpus: u32,
    /// Physical memory in MiB.
    pub memory_mb: u64,
}

impl HostCapacity {
    /// The host this daemon runs on.
    #[must_use]
    pub fn probe() -> Self {
        Self {
            cpus: arcbox_hypervisor::default_vm_cpu_count(),
            memory_mb: arcbox_hypervisor::host_memory_size() / (1024 * 1024),
        }
    }

    /// Rejects a VM size the host cannot back.
    ///
    /// # Errors
    ///
    /// Returns a config error naming the allowed range.
    pub fn check(self, cpus: u32, memory_mb: u64) -> Result<()> {
        if cpus == 0 || cpus > self.cpus {
            return Err(CoreError::config(format!(
                "cpus must be between 1 and {} (the host's logical CPUs), got {cpus}",
                self.cpus
            )));
        }
        if memory_mb < MIN_SYSTEM_VM_MEMORY_MB || memory_mb > self.memory_mb {
            return Err(CoreError::config(format!(
                "memory_mb must be between {MIN_SYSTEM_VM_MEMORY_MB} and {} (the host's \
                 physical memory), got {memory_mb}",
                self.memory_mb
            )));
        }
        Ok(())
    }
}

/// The System VM's CPU and memory limits and the host's capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemVmResources {
    /// vCPUs the System VM boots with.
    pub cpus: u32,
    /// Memory the System VM boots with, in MiB.
    pub memory_mb: u64,
    /// The host's capacity.
    pub host: HostCapacity,
}

/// Resolve a host-IP binding string for a forwarded port.
///
/// Empty or `"0.0.0.0"` means "no particular address" and resolves to
/// `unspecified` — all interfaces or loopback, per
/// `DockerConfig::expose_ports_to_lan`; anything else must parse as an IPv4
/// address (returns `None` if it does not). Sandbox exposures pass
/// `"127.0.0.1"` so untrusted workloads are reachable only on loopback
/// whatever the policy says.
fn resolve_bind_ip(host_ip_str: &str, unspecified: Ipv4Addr) -> Option<Ipv4Addr> {
    if host_ip_str.is_empty() || host_ip_str == "0.0.0.0" {
        Some(unspecified)
    } else {
        host_ip_str.parse().ok()
    }
}

/// Inbound port-forwarding rules per container.
///
/// Maps each canonical container ID to its machine and complete host-to-guest
/// bindings. The destination port participates in refresh equality.
/// The machine name is needed so teardown reaches the right
/// inbound listener when both utility VMs are active concurrently.
#[cfg(target_os = "macos")]
type InboundRulesMap =
    Arc<TokioRwLock<HashMap<String, (String, Vec<(Ipv4Addr, u16, u16, InboundProtocol)>)>>>;
/// Per-machine inbound listener managers, keyed by machine name.
#[cfg(target_os = "macos")]
type InboundListenerMap = Arc<TokioRwLock<HashMap<String, InboundListenerSlot>>>;

#[cfg(target_os = "macos")]
enum InboundSyncMode<'a> {
    /// Strict callers (sandbox expose, direct start, Kubernetes LB) fail when
    /// bindings were requested and zero listeners are live afterwards.
    Strict,
    /// Snapshot reconciliation isolates per-binding bind failures into `backoff`
    /// and skips bindings that are still cooling down.
    Reconcile {
        backoff: &'a mut host_network::BindBackoffTracker,
        now: tokio::time::Instant,
    },
}

struct KubernetesHostEndpoint {
    port: u16,
    context_name: String,
}

pub struct Runtime {
    /// Configuration.
    config: Config,
    /// The machine `abctl` acts on without a name; seeded from
    /// `config.machine.default_machine`, changed by `set_default_machine`.
    default_machine: std::sync::RwLock<Option<String>>,
    /// Actual loopback port owned by the daemon's Kubernetes proxy. Set once
    /// after bind and before this runtime is exposed through the control plane.
    kubernetes_host_endpoint: OnceLock<KubernetesHostEndpoint>,
    /// Event bus.
    event_bus: EventBus,
    /// VM manager.
    vm_manager: Arc<VmManager>,
    /// Machine manager.
    machine_manager: Arc<MachineManager>,
    /// Lifecycle manager for the single System VM. amd64 runs inside it via the
    /// active backend's translator (VZ→Rosetta, HV→FEX) rather than on a
    /// separate VM.
    vm_lifecycle: Arc<VmLifecycleManager>,
    /// Observation tagged with the guest incarnation that produced it.
    storage_health: watch::Sender<(u64, Option<arcbox_connect::v1::StorageHealth>)>,
    storage_recovery: storage_recovery::StorageRecovery,
    /// Container backend that drives ensure-ready / dockerd plumbing for the
    /// System VM.
    container_backend: DynContainerBackend,
    /// Network manager.
    network_manager: Arc<NetworkManager>,
    /// Host-side runtime migration manager.
    migration_manager: Arc<MigrationManager>,
    /// macOS guest machine manager (Apple Silicon only).
    #[cfg(target_os = "macos")]
    mac_machine_manager: Arc<MacMachineManager>,
    /// Linux machine image registry (published distro rootfs images).
    machine_image_manager: Arc<arcbox_image::machine_image::MachineImageManager>,
    /// Inbound listener managers keyed by machine name, for port
    /// forwarding via L2 frame injection (macOS). Each utility VM owns its
    /// own bridge interface and therefore its own listener.
    #[cfg(target_os = "macos")]
    inbound_listeners: InboundListenerMap,
    /// Tracks which inbound rules belong to each container, plus the
    /// machine those rules live on, so teardown reaches the right
    /// listener (macOS).
    #[cfg(target_os = "macos")]
    inbound_rules: InboundRulesMap,
    /// Port forwarders for each container (non-macOS fallback).
    #[cfg(not(target_os = "macos"))]
    port_forwarders: Arc<TokioRwLock<HashMap<String, PortForwarder>>>,
    /// Host listener keys of exposed sandbox ports, keyed by sandbox ID, so
    /// Stop/Remove can tear down every listener a sandbox owns.
    sandbox_port_keys: Arc<TokioRwLock<HashMap<String, Vec<String>>>>,
    /// How each Kubernetes LoadBalancer port fared on the last reconcile.
    /// The lock also serializes reconciles against closing the listeners.
    kubernetes_lb_ports: TokioMutex<kubernetes_lb::LoadBalancerPorts>,
    /// Sandbox DNS owners, kept separate from container DNS so an agent
    /// restart can clear only sandbox host state before relay reuse.
    sandbox_dns_ids: Arc<TokioRwLock<HashSet<String>>>,
    /// Generation fence for cleanup racing RPC-created host state.
    /// ponytail: keep one fence until unrelated cleanup retries are measurable.
    sandbox_host_state: TokioMutex<u64>,
    /// The host sandbox location (ADR 0011), once the daemon composed it.
    /// Reached as the agent of [`HOST_SANDBOX_ROUTE`].
    #[cfg(target_os = "macos")]
    host_sandboxes: OnceLock<Arc<arcbox_host_sandbox::HostSandboxes>>,
    /// Authoritative resource claims, addresses, and revisions shared with DNS consumers.
    dns_registry: Arc<RwLock<Registry>>,
    /// Lifecycle operations for one canonical container ID share the same lock.
    container_lifecycle: Mutex<HashMap<String, Weak<TokioMutex<()>>>>,
    host_network: host_network::HostNetwork,
    /// Maps a container's unique name to its canonical ID, so teardown can
    /// resolve the name/short-ID a client used without a guest inspect
    /// round-trip. Populated at registration, updated on rename, cleared with
    /// the rest of the container's host state.
    container_aliases: Arc<TokioRwLock<HashMap<String, String>>>,
    /// Fan-out for System VM machine stats: one guest stream shared by all
    /// subscribers, none while nobody watches.
    stats_hub: Arc<crate::stats_hub::StatsHub<crate::stats_hub::AgentStatsSource>>,
    /// Per-machine stats hubs, created lazily on first watch (the System VM
    /// hub lives in `stats_hub`). A hub whose machine is gone simply fails
    /// its next open; idle hubs hold no guest stream.
    machine_stats_hubs: Arc<
        TokioRwLock<
            HashMap<String, Arc<crate::stats_hub::StatsHub<crate::stats_hub::AgentStatsSource>>>,
        >,
    >,
}

// The port value types moved to the computer layer with the exposure
// protocols; re-exported so `arcbox_core::SandboxPortExposure` paths keep
// resolving during the migration.
pub use arcbox_computer::ports::{SandboxPortExposure, SandboxPortMapping, SandboxPortProtocol};

impl Runtime {
    /// Creates a new runtime with the given configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if initialization fails.
    pub fn new(config: Config) -> Result<Self> {
        let mut vm_lifecycle_config = VmLifecycleConfig::default();

        // Propagate config.vm defaults into VM lifecycle so every entry
        // point (daemon, machine, diagnose, API server) uses the same values.
        vm_lifecycle_config.default_vm.cpus = config.vm.effective_cpus();
        vm_lifecycle_config.default_vm.memory_mb = config.vm.memory_mb;
        vm_lifecycle_config.backend = config.vm.backend;
        if let Some(ref kernel) = config.vm.kernel_path {
            vm_lifecycle_config.default_vm.kernel = Some(kernel.clone());
        }

        // Dev/test knob (e.g. the idle-balloon e2e): shorten the idle
        // timeout so an idle shrink happens within a test budget.
        if let Ok(secs) = std::env::var(arcbox_constants::env::IDLE_TIMEOUT_SECS)
            && let Ok(secs) = secs.parse::<u64>()
            && secs > 0
        {
            vm_lifecycle_config.idle_timeout = std::time::Duration::from_secs(secs);
        }

        Self::with_vm_lifecycle_config(config, vm_lifecycle_config)
    }

    /// Creates a new runtime with custom VM lifecycle configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if initialization fails.
    pub fn with_vm_lifecycle_config(
        config: Config,
        mut vm_lifecycle_config: VmLifecycleConfig,
    ) -> Result<Self> {
        vm_lifecycle_config.guest_docker_vsock_port =
            Some(config.container.guest_docker_vsock_port);
        vm_lifecycle_config.container_network = config.container.cidr;
        vm_lifecycle_config.dns_domain = config.network.dns_domain.clone();
        vm_lifecycle_config.allow_unpinned_boot_manifest =
            config.profile == arcbox_constants::paths::ArcboxProfile::Development;

        let event_bus = EventBus::new();
        let snapshot_dir = config.data_dir.join("snapshots");
        let vm_manager = Arc::new(VmManager::new(snapshot_dir));
        let network_manager = Arc::new(NetworkManager::new(arcbox_net::NetConfig {
            dns: arcbox_net::dns::DnsConfig::default()
                .with_local_domain(config.network.dns_domain.as_str()),
            ..Default::default()
        }));
        let dns_registry = network_manager.dns_registry();
        *dns_registry.write().expect("DNS registry lock poisoned") =
            dns_reservations::registry(&config.network.dns_domain)?;

        // Every VM's datapath is wired to the host the same way: the DNS
        // registry it shares with the host DnsService, and the operator's
        // egress proxy policy. `system` probes the Mac's proxy settings here,
        // once per daemon start.
        let host_network = HostNetwork {
            dns: Some(network_manager.shared_dns()),
            proxy: config.network.proxy_settings().resolve(),
        };

        let machine_manager = Arc::new(MachineManager::new(
            Arc::clone(&vm_manager),
            config.data_dir.clone(),
            host_network,
            event_bus.clone(),
        ));

        // Host-side route installation is composed here and injected into the
        // engine: the engine fires the hook after the VM starts, the hook
        // owns bridge discovery + helper retries (macOS-only concern).
        #[cfg(target_os = "macos")]
        if config.container.cidr == arcbox_constants::container_network::ContainerNetwork::default()
        {
            vm_lifecycle_config.route_hook = Some(crate::route_reconciler::system_vm_route_hook(
                &machine_manager,
                &event_bus,
                arcbox_engine::vm_lifecycle::DEFAULT_MACHINE_NAME,
                config.container.cidr,
            ));
        }

        // Build the single System VM. The daemon runs one utility VM (default
        // backend VZ); amd64 workloads run inside it via the active backend's
        // x86 translator (VZ→Rosetta, HV→FEX), so there is no separate VM.
        let system_lifecycle = Arc::new(VmLifecycleManager::new(
            machine_manager.clone(),
            event_bus.clone(),
            config.data_dir.clone(),
            vm_lifecycle_config,
        )?);
        let system_backend = create_backend(
            &config.container,
            Arc::clone(&system_lifecycle),
            Arc::clone(&machine_manager),
            DEFAULT_MACHINE_NAME,
        );

        let migration_manager = Arc::new(MigrationManager::new(config.docker.socket_path.clone()));

        #[cfg(target_os = "macos")]
        let mac_machine_manager = Arc::new(MacMachineManager::new(&config.data_dir));

        let machine_image_manager = Arc::new(
            arcbox_image::machine_image::MachineImageManager::new(&config.data_dir),
        );

        let stats_hub = crate::stats_hub::StatsHub::new(crate::stats_hub::AgentStatsSource::new(
            Arc::clone(&machine_manager),
            DEFAULT_MACHINE_NAME,
        ));

        Ok(Self {
            storage_recovery: storage_recovery::StorageRecovery::load(&config.data_dir)?,
            default_machine: std::sync::RwLock::new(config.machine.default_machine.clone()),
            config,
            kubernetes_host_endpoint: OnceLock::new(),
            event_bus,
            vm_manager,
            machine_manager,
            vm_lifecycle: system_lifecycle,
            storage_health: watch::channel((0, None)).0,
            container_backend: system_backend,
            network_manager,
            migration_manager,
            #[cfg(target_os = "macos")]
            mac_machine_manager,
            machine_image_manager,
            #[cfg(target_os = "macos")]
            inbound_listeners: Arc::new(TokioRwLock::new(HashMap::new())),
            #[cfg(target_os = "macos")]
            inbound_rules: Arc::new(TokioRwLock::new(HashMap::new())),
            #[cfg(not(target_os = "macos"))]
            port_forwarders: Arc::new(TokioRwLock::new(HashMap::new())),
            sandbox_port_keys: Arc::new(TokioRwLock::new(HashMap::new())),
            kubernetes_lb_ports: TokioMutex::default(),
            sandbox_dns_ids: Arc::new(TokioRwLock::new(HashSet::new())),
            sandbox_host_state: TokioMutex::new(0),
            #[cfg(target_os = "macos")]
            host_sandboxes: OnceLock::new(),
            dns_registry,
            container_lifecycle: Mutex::default(),
            host_network: host_network::HostNetwork::default(),
            container_aliases: Arc::new(TokioRwLock::new(HashMap::new())),
            stats_hub,
            machine_stats_hubs: Arc::new(TokioRwLock::new(HashMap::new())),
        })
    }

    /// Snapshot the host cleanup generation before a guest RPC.
    pub async fn sandbox_host_state_generation(&self) -> u64 {
        *self.sandbox_host_state.lock().await
    }

    /// Fence a cleanup or host-side sandbox state mutation.
    pub async fn lock_sandbox_host_state(&self) -> TokioMutexGuard<'_, u64> {
        self.sandbox_host_state.lock().await
    }

    /// Serializes lifecycle operations for one complete Docker container ID.
    pub async fn lock_container_lifecycle(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .container_lifecycle
                .lock()
                .expect("container lifecycle locks poisoned");
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(TokioMutex::new(()));
                locks.insert(id.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }

    /// Subscribes to live System VM machine stats (see
    /// [`crate::stats_hub::StatsHub::subscribe`]). Passive observation:
    /// subscribing never records VM activity or blocks idle reclaim.
    #[must_use]
    pub fn subscribe_machine_stats(
        &self,
    ) -> tokio::sync::broadcast::Receiver<arcbox_connect::v1::MachineStats> {
        self.stats_hub.subscribe()
    }

    /// Subscribes to live stats for a named machine, lazily creating its
    /// fan-out hub. The default machine reuses the System VM hub.
    pub async fn subscribe_machine_stats_for(
        &self,
        name: &str,
    ) -> tokio::sync::broadcast::Receiver<arcbox_connect::v1::MachineStats> {
        if name == DEFAULT_MACHINE_NAME {
            return self.stats_hub.subscribe();
        }
        if let Some(hub) = self.machine_stats_hubs.read().await.get(name) {
            return hub.subscribe();
        }
        let mut hubs = self.machine_stats_hubs.write().await;
        let hub = hubs.entry(name.to_string()).or_insert_with(|| {
            crate::stats_hub::StatsHub::new(crate::stats_hub::AgentStatsSource::new(
                Arc::clone(&self.machine_manager),
                name,
            ))
        });
        hub.subscribe()
    }

    /// Returns the configuration.
    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// Records the host endpoint owned by the Kubernetes API proxy.
    ///
    /// # Errors
    ///
    /// Returns an error for port zero, an unsafe context name, or a duplicate set.
    pub fn set_kubernetes_host_endpoint(&self, port: u16, context_name: String) -> Result<()> {
        if port == 0 {
            return Err(CoreError::config(
                "Kubernetes host port must be the actual bound port",
            ));
        }
        let bytes = context_name.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 253
            || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(CoreError::config("Invalid Kubernetes context name"));
        }
        self.kubernetes_host_endpoint
            .set(KubernetesHostEndpoint { port, context_name })
            .map_err(|_| CoreError::invalid_state("Kubernetes host port already configured"))
    }

    fn kubernetes_host_endpoint(&self) -> Result<&KubernetesHostEndpoint> {
        self.kubernetes_host_endpoint.get().map_or_else(
            || {
                Err(CoreError::invalid_state(
                    "Kubernetes host proxy is unavailable",
                ))
            },
            Ok,
        )
    }

    /// Returns the event bus.
    #[must_use]
    pub const fn event_bus(&self) -> &EventBus {
        &self.event_bus
    }

    /// Returns the VM manager.
    #[must_use]
    pub const fn vm_manager(&self) -> &Arc<VmManager> {
        &self.vm_manager
    }

    /// Returns the machine manager.
    #[must_use]
    pub const fn machine_manager(&self) -> &Arc<MachineManager> {
        &self.machine_manager
    }

    /// Returns the network manager.
    #[must_use]
    pub const fn network_manager(&self) -> &Arc<NetworkManager> {
        &self.network_manager
    }

    /// Returns the host-side migration manager.
    #[must_use]
    pub const fn migration_manager(&self) -> &Arc<MigrationManager> {
        &self.migration_manager
    }

    /// Returns the macOS guest machine manager (Apple Silicon only).
    #[cfg(target_os = "macos")]
    #[must_use]
    pub const fn mac_machine_manager(&self) -> &Arc<MacMachineManager> {
        &self.mac_machine_manager
    }

    /// Returns the Linux machine image registry.
    #[must_use]
    pub const fn machine_image_manager(
        &self,
    ) -> &Arc<arcbox_image::machine_image::MachineImageManager> {
        &self.machine_image_manager
    }

    /// Returns the VM lifecycle manager.
    #[must_use]
    pub const fn vm_lifecycle(&self) -> &Arc<VmLifecycleManager> {
        &self.vm_lifecycle
    }

    /// Returns the selected container backend implementation.
    #[must_use]
    pub fn container_backend(&self) -> &DynContainerBackend {
        &self.container_backend
    }

    /// Returns the configured guest Docker vsock port.
    #[must_use]
    pub const fn guest_docker_vsock_port(&self) -> u32 {
        self.config.container.guest_docker_vsock_port
    }

    /// Ensures the default VM is running and ready for container operations.
    ///
    /// This is the main entry point for automatic VM lifecycle management.
    /// If the VM is not running, it will be created and started automatically.
    /// This method is idempotent and safe to call multiple times.
    ///
    /// Returns the vsock CID of the running VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the VM cannot be started or becomes unhealthy.
    pub async fn ensure_vm_ready(&self) -> Result<u32> {
        self.container_backend.ensure_ready().await
    }

    /// Ensures the System VM is running and ready, returning its guest CID.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying VM cannot be started or becomes
    /// unhealthy.
    pub async fn ensure_system_vm_ready(&self) -> Result<u32> {
        self.container_backend.ensure_ready().await
    }

    /// Notes host-side activity on the System VM (idle-clock reset + idle
    /// exit). Called per proxied Docker request; never boots a stopped VM.
    pub fn note_system_vm_activity(&self) {
        self.vm_lifecycle.note_activity();
    }

    /// Notes activity and holds the System VM out of idle until the scope
    /// drops. For long-lived proxied operations (pulls, builds, streams).
    pub fn begin_system_vm_activity(&self) -> arcbox_engine::vm_lifecycle::ActivityScope {
        self.vm_lifecycle.begin_activity()
    }

    /// Captures a debug snapshot (virtio queues + vCPU exit counters)
    /// of the System VM.
    ///
    /// Custom-VMM backends only — empty under VZ (see
    /// [`arcbox_vmm::Vmm::debug_snapshot`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the System VM's VMM has not been created.
    pub fn system_vm_debug_snapshot(&self) -> Result<arcbox_vmm::VmDebugSnapshot> {
        self.machine_manager
            .debug_snapshot(DEFAULT_MACHINE_NAME)
            .map_err(CoreError::from)
    }

    /// Returns the System VM's current hypervisor backend.
    #[must_use]
    pub fn system_vm_backend(&self) -> arcbox_vmm::VmBackend {
        self.vm_lifecycle.backend()
    }

    /// The backend the System VM boots with on this host: the configured
    /// one, or QEMU on an Apple silicon Mac without hardware virtualization
    /// ([`arcbox_vmm::VmBackend::on_host`]).
    ///
    /// # Errors
    ///
    /// Returns why the host cannot run it
    /// ([`arcbox_vmm::VmBackend::require_host`]): a Linux host without KVM,
    /// an Intel Mac without hardware virtualization or configured for QEMU.
    pub fn effective_system_vm_backend(
        &self,
    ) -> std::result::Result<arcbox_vmm::VmBackend, &'static str> {
        let backend = self.vm_lifecycle.effective_backend();
        backend
            .require_host(arcbox_engine::host_virtualization())
            .map(|()| backend)
    }

    /// Refuses a System VM boot on `backend` the host cannot run, and hands
    /// the VM manager the QEMU it runs when `backend` is QEMU. Checked before
    /// anything is recorded, written or downloaded.
    async fn prepare_system_vm_backend(&self, backend: arcbox_vmm::VmBackend) -> Result<()> {
        backend
            .require_host(arcbox_engine::host_virtualization())
            .map_err(arcbox_vmm::VmmError::PlatformUnsupported)?;
        if backend != arcbox_vmm::VmBackend::Qemu {
            return Ok(());
        }
        let binary = crate::qemu::binary(&self.config).await?;
        tracing::info!(binary = %binary.display(), "System VM boots on QEMU");
        let run_dir = self.config.qemu_run_dir();
        initialization::ensure_private_runtime_dir(&run_dir)?;
        self.machine_manager
            .vm_manager()
            .set_qemu_host(arcbox_vmm::QemuHost { binary, run_dir })?;
        Ok(())
    }

    /// Whether this host can run sandboxes on the System VM's *current*
    /// backend, and why not when it cannot.
    ///
    /// Re-evaluated per call: `switch_system_vm_backend` changes the
    /// backend half at runtime, and off macOS the hardware probe is not
    /// cached either.
    #[must_use]
    pub fn sandbox_nested_virt(&self) -> arcbox_computer::NestedVirtCapability {
        arcbox_computer::nested_virt_for_backend(self.vm_lifecycle.effective_backend())
    }

    /// Switches the System VM's hypervisor backend and restarts the VM so it
    /// takes effect. On an Apple silicon Mac without hardware virtualization
    /// the restart boots QEMU whatever the recorded backend
    /// ([`Self::effective_system_vm_backend`]).
    ///
    /// When the backend is unchanged this only ensures the System VM is running
    /// (an earlier switch may have recorded the backend and then failed to
    /// boot). Otherwise the System VM is gracefully stopped, its backend
    /// updated, and the VM rebooted on the new backend. The persistent dockerd
    /// data image is preserved, so containers
    /// and images survive; but because the kernel command line differs between
    /// backends (HV pins `earlycon=pl011`), the reboot detects config drift and
    /// recreates the machine record, regenerating its SSH host keys. The choice
    /// is persisted in the machine config so it survives daemon restarts.
    /// Running containers are stopped by the restart.
    ///
    /// # Errors
    ///
    /// Returns an error if the backend cannot be applied or the VM cannot be
    /// restarted on the new backend; and, before recording anything or
    /// downloading boot assets, [`arcbox_vmm::VmmError::PlatformUnsupported`]
    /// when the host cannot run the backend (a Linux host without KVM, an
    /// Intel Mac without hardware virtualization or asked for QEMU) and
    /// `InvalidState` when the restart needs a QEMU that is not configured.
    pub async fn switch_system_vm_backend(&self, backend: arcbox_vmm::VmBackend) -> Result<()> {
        let _operation = self
            .storage_recovery
            .operation
            .try_lock()
            .map_err(|_| CoreError::invalid_state("another System VM operation is running"))?;
        self.ensure_storage_writes_available(DEFAULT_MACHINE_NAME)?;
        self.prepare_system_vm_backend(
            backend.on_host(arcbox_engine::host_virtualization().available),
        )
        .await?;
        let lifecycle = &self.vm_lifecycle;
        if lifecycle.backend() == backend {
            // Already on the requested backend — but an earlier switch may have
            // recorded it and then failed to boot, leaving the VM down even
            // though the backend matches. Ensure it is actually running rather
            // than reporting success while Docker is unreachable.
            lifecycle.ensure_ready().await?;
            return Ok(());
        }

        let machine_name = lifecycle.machine_name().to_string();
        tracing::info!(
            from = lifecycle.backend().as_str(),
            to = backend.as_str(),
            "switching System VM backend; restarting the System VM"
        );

        // Stop, record the new backend on both the persisted machine and the
        // lifecycle manager, and reboot inside one serialized lifecycle actor
        // turn so a concurrent `ensure_ready` caller cannot boot the old
        // backend between shutdown and reconfiguration.
        let machine_manager = Arc::clone(&self.machine_manager);
        let lifecycle_for_reconfigure = Arc::clone(lifecycle);
        lifecycle
            .reconfigure_and_restart(move || {
                if machine_manager.exists(&machine_name) {
                    machine_manager.set_backend(&machine_name, backend)?;
                }
                lifecycle_for_reconfigure.set_backend(backend);
                Ok(())
            })
            .await?;

        tracing::info!(backend = backend.as_str(), "System VM backend switched");
        Ok(())
    }

    /// The System VM's CPU and memory limits, with the host's capacity.
    #[must_use]
    pub fn system_vm_resources(&self) -> SystemVmResources {
        let desired = self.vm_lifecycle.default_vm_config();
        SystemVmResources {
            cpus: desired.cpus,
            memory_mb: desired.memory_mb,
            host: HostCapacity::probe(),
        }
    }

    /// Changes the System VM's CPU and memory limits, persists them to the
    /// user's `config.toml`, and recreates the System VM so they take effect.
    ///
    /// A zero field keeps the current value. Nothing is written or restarted
    /// when the result equals the current limits.
    ///
    /// # Errors
    ///
    /// Returns an error if a limit is outside `1..=host cpus` or
    /// `512..=host memory` MiB, the config file cannot be written, or the
    /// System VM fails to stop or boot; and, before writing the config or
    /// downloading boot assets, [`arcbox_vmm::VmmError::PlatformUnsupported`]
    /// when the host cannot run the System VM's backend
    /// ([`Self::effective_system_vm_backend`]) and `InvalidState` when the
    /// restart needs a QEMU that is not configured.
    pub async fn resize_system_vm(&self, cpus: u32, memory_mb: u64) -> Result<SystemVmResources> {
        self.resize_system_vm_in(&crate::config::writable_user_config_path(), cpus, memory_mb)
            .await
    }

    pub(super) async fn resize_system_vm_in(
        &self,
        path: &std::path::Path,
        cpus: u32,
        memory_mb: u64,
    ) -> Result<SystemVmResources> {
        let _operation = self
            .storage_recovery
            .operation
            .try_lock()
            .map_err(|_| CoreError::invalid_state("another System VM operation is running"))?;
        self.ensure_storage_writes_available(DEFAULT_MACHINE_NAME)?;
        self.prepare_system_vm_backend(self.vm_lifecycle.effective_backend())
            .await?;
        let current = self.system_vm_resources();
        let cpus = if cpus == 0 { current.cpus } else { cpus };
        let memory_mb = if memory_mb == 0 {
            current.memory_mb
        } else {
            memory_mb
        };
        current.host.check(cpus, memory_mb)?;
        if cpus == current.cpus && memory_mb == current.memory_mb {
            return Ok(current);
        }

        // Persist first: a limit the daemon applied but forgot on restart
        // would be worse than one it refused to apply.
        crate::config::persist::set_vm_resources(path, cpus, memory_mb)?;

        let lifecycle = &self.vm_lifecycle;
        tracing::info!(
            from_cpus = current.cpus,
            from_memory_mb = current.memory_mb,
            cpus,
            memory_mb,
            config = %path.display(),
            "resizing the System VM; restarting it"
        );
        // Stop, change the desired size, and reboot inside one serialized
        // lifecycle actor turn so concurrent `ensure_ready` callers cannot
        // preemptively boot the old size.
        let lifecycle_for_reconfigure = Arc::clone(lifecycle);
        lifecycle
            .reconfigure_and_restart(move || {
                lifecycle_for_reconfigure.set_resources(cpus, memory_mb);
                Ok(())
            })
            .await?;
        tracing::info!(cpus, memory_mb, "System VM resized");
        Ok(self.system_vm_resources())
    }

    /// Returns the default machine name used for automatic VM lifecycle.
    #[must_use]
    pub const fn default_machine_name(&self) -> &'static str {
        DEFAULT_MACHINE_NAME
    }

    /// Returns the System VM incarnation counter, bumped on every stop.
    ///
    /// The Docker proxy reads this on each request to detect a restart (e.g. a
    /// backend switch) synchronously, rather than racing an async event.
    #[must_use]
    pub fn system_vm_restart_generation(&self) -> u64 {
        self.vm_lifecycle.restart_generation()
    }

    /// Subscribes to the System VM's lifecycle state transitions.
    ///
    /// This is the only signal that reports the VM coming *up*; the restart
    /// generation above only marks it going down.
    #[must_use]
    pub fn subscribe_system_vm_state(&self) -> watch::Receiver<VmLifecycleState> {
        self.vm_lifecycle.subscribe_state()
    }

    /// Returns the number of host-side active operations currently holding the
    /// System VM out of idle.
    #[must_use]
    pub fn system_vm_active_ops(&self) -> usize {
        self.vm_lifecycle.active_ops()
    }

    /// Re-syncs the System VM's wall clock from the host.
    ///
    /// The agent applies the ping's `timestamp_secs` via `clock_settime`, so
    /// a bare ping is the sync. Neither backend steps the guest clock across
    /// a host sleep — the guest drifts by the accumulated sleep time — so
    /// the daemon's power observer calls this on every wake (ABX-518).
    ///
    /// Returns `false` without pinging when the VM is not ready (nothing to
    /// sync; the boot path sets the clock on the next readiness).
    ///
    /// # Errors
    /// Returns an error if the agent is unreachable or the ping fails.
    pub async fn sync_system_vm_clock(&self) -> Result<bool> {
        if !self.vm_lifecycle.subscribe_state().borrow().is_ready() {
            return Ok(false);
        }
        Arc::clone(&self.machine_manager)
            .ping_agent(DEFAULT_MACHINE_NAME.to_string())
            .await?;
        Ok(true)
    }

    /// Rejects writes to System VM storage while recovery protection is active.
    ///
    /// # Errors
    /// Returns an error if storage is protected, reserved, or its hold cannot be read.
    pub fn ensure_storage_writes_available(&self, machine_name: &str) -> arcbox_engine::Result<()> {
        // The host location writes the daemon's data directory, not a
        // machine's disk.
        if machine_name == HOST_SANDBOX_ROUTE {
            return Ok(());
        }
        if matches!(machine_name, DEFAULT_MACHINE_NAME | "rosetta")
            && self.storage_writes_protected()
        {
            return Err(arcbox_engine::EngineError::invalid_state(
                "System VM storage is protected; use abctl disk recover",
            ));
        }
        self.machine_manager.ensure_storage_available(machine_name)
    }

    /// Trims a machine's data filesystems so the host reclaims the space
    /// they freed; returns the bytes the guest reported trimmed. The System
    /// VM is `DEFAULT_MACHINE_NAME`.
    ///
    /// # Errors
    /// Returns an error if the machine is not running, its agent is
    /// unreachable, or a filesystem refused the trim.
    pub async fn trim_machine_disk(&self, machine_name: &str) -> Result<u64> {
        self.ensure_storage_writes_available(machine_name)?;
        Arc::clone(&self.machine_manager)
            .trim_disk(machine_name.to_owned())
            .await
            .map_err(CoreError::from)
    }

    /// Requests clean guest file page-cache reclamation on a running machine.
    ///
    /// # Errors
    /// Returns an error if the machine is not running, its agent is
    /// unreachable, or the agent returns an error frame.
    pub async fn reclaim_machine_memory(
        &self,
        machine_name: &str,
        request: ReclaimMemoryRequest,
    ) -> Result<ReclaimMemoryResponse> {
        Arc::clone(&self.machine_manager)
            .reclaim_memory(machine_name.to_owned(), request)
            .await
            .map_err(CoreError::from)
    }

    /// Asks a running distro machine to serve its root filesystem to the
    /// host over NFSv3 and returns the endpoint to mount.
    ///
    /// # Errors
    /// Returns an error if the machine is not running, its agent is
    /// unreachable, or the agent refused the export.
    pub async fn ensure_machine_export(
        &self,
        machine_name: &str,
        request: EnsureMachineExportRequest,
    ) -> Result<EnsureMachineExportResponse> {
        Arc::clone(&self.machine_manager)
            .ensure_export(machine_name.to_owned(), request)
            .await
            .map_err(CoreError::from)
    }

    /// Returns the guest dockerd vsock port for the System VM.
    #[must_use]
    pub const fn system_vm_docker_vsock_port(&self) -> u32 {
        self.config.container.guest_docker_vsock_port
    }

    /// Returns whether the System VM can run `linux/amd64` workloads.
    ///
    /// The x86_64 translator follows the System VM's backend:
    /// - **VZ** uses Apple Rosetta — requires Apple Silicon *and* the System
    ///   VM actually wiring the Rosetta share (`default_vm.rosetta`). If Rosetta
    ///   is disabled the VZ guest has no x86 `binfmt` handler.
    /// - **HV** and **QEMU** use FEX, which requires the interpreter
    ///   provisioned in the active boot generation's runtime assets and
    ///   transported to the guest over the `arcbox` VirtioFS share. The guest
    ///   agent registers the `binfmt_misc` handler after verifying and
    ///   materializing FEX onto Btrfs.
    ///
    /// Fail-closed (ABX-375): when the active backend's translator is
    /// unavailable, amd64 requests must return a clear error rather than
    /// silently falling back.
    #[must_use]
    pub fn amd64_runtime_supported(&self) -> bool {
        match self.vm_lifecycle.effective_backend() {
            arcbox_vmm::VmBackend::Vz => {
                cfg!(all(target_os = "macos", target_arch = "aarch64"))
                    && self.vm_lifecycle.config().default_vm.rosetta
            }
            arcbox_vmm::VmBackend::Hv | arcbox_vmm::VmBackend::Qemu => {
                let boot_assets = self.vm_lifecycle.boot_assets();
                boot_assets
                    .cached_manifest_has_binary("FEX")
                    .unwrap_or(false)
                    && self
                        .config
                        .data_dir
                        .join("runtime")
                        .join(&boot_assets.config().version)
                        .join("bin")
                        .join("FEX")
                        .is_file()
            }
        }
    }

    /// Gets an agent client for a machine.
    ///
    /// On macOS, this uses the hypervisor layer to establish vsock connections.
    /// On Linux, it creates a direct `AF_VSOCK` connection.
    ///
    /// # Errors
    /// Returns an error if the machine is not found or connection fails.
    /// [`HOST_SANDBOX_ROUTE`] names the host sandbox location instead of a
    /// machine.
    #[cfg(target_os = "macos")]
    pub fn get_agent(
        &self,
        machine_name: &str,
    ) -> Result<arcbox_engine::agent_client::AgentClient> {
        if machine_name == HOST_SANDBOX_ROUTE {
            return self.connect_host_sandboxes().map_err(CoreError::from);
        }
        self.machine_manager
            .connect_agent(machine_name)
            .map_err(CoreError::from)
    }

    /// Whether sandbox `id` lives at the host location: never, off macOS.
    #[cfg(not(target_os = "macos"))]
    #[must_use]
    pub const fn owns_host_sandbox(&self, _id: &str) -> bool {
        false
    }

    /// Whether checkpoint `id` lives at the host location: never, off macOS.
    #[cfg(not(target_os = "macos"))]
    #[must_use]
    pub const fn owns_host_snapshot(&self, _id: &str) -> bool {
        false
    }

    /// The host location runs only on macOS.
    #[cfg(not(target_os = "macos"))]
    #[must_use]
    pub const fn host_sandbox_capabilities(&self) -> Option<HostSandboxCapabilities> {
        None
    }

    /// Gets an agent client for a machine (Linux version).
    #[cfg(target_os = "linux")]
    pub fn get_agent(
        &self,
        machine_name: &str,
    ) -> Result<arcbox_engine::agent_client::AgentClient> {
        self.machine_manager
            .connect_agent(machine_name)
            .map_err(CoreError::from)
    }

    /// Opens a connection to the System VM's agent.
    ///
    /// `connect_agent` is a blocking hypervisor call, so it runs off the
    /// async executor. The transport it yields is blocking on the HV
    /// socketpair and async on VZ/Linux vsock: unary RPCs work on both, a
    /// caller wanting the `*_blocking` variants dispatches on
    /// [`AgentClient::is_blocking`](arcbox_engine::agent_client::AgentClient::is_blocking)
    /// (`sync_guest_clock` is the reference pattern).
    ///
    /// # Errors
    ///
    /// Returns an error if the System VM is not running or the agent cannot
    /// be reached.
    pub async fn connect_system_agent(&self) -> Result<arcbox_engine::agent_client::AgentClient> {
        let machine_manager = Arc::clone(&self.machine_manager);
        tokio::task::spawn_blocking(move || machine_manager.connect_agent(DEFAULT_MACHINE_NAME))
            .await
            .map_err(|e| CoreError::Vm(format!("agent connect task panicked: {e}")))?
            .map_err(CoreError::from)
    }

    /// Opens the System VM's agent connection for one captured physical run.
    ///
    /// # Errors
    /// Returns an error if the expected VM is unavailable, replaced, or cannot connect.
    pub async fn connect_system_agent_expected(
        &self,
        expected: VmIncarnation,
    ) -> Result<arcbox_engine::agent_client::AgentClient> {
        let machine_manager = Arc::clone(&self.machine_manager);
        tokio::task::spawn_blocking(move || {
            machine_manager.connect_agent_expected(DEFAULT_MACHINE_NAME, &expected)
        })
        .await
        .map_err(|e| CoreError::Vm(format!("agent connect task panicked: {e}")))?
        .map_err(CoreError::from)
    }

    /// Connects to a machine's guest service via vsock port.
    ///
    /// # Errors
    ///
    /// Returns an error if the machine is not running or the vsock port is not reachable.
    pub fn connect_vsock_port(&self, machine_name: &str, port: u32) -> Result<std::os::fd::RawFd> {
        self.machine_manager
            .connect_vsock_port(machine_name, port)
            .map_err(CoreError::from)
    }

    /// Opens a guest service connection for one captured physical VM run.
    ///
    /// # Errors
    /// Returns an error if the expected VM is unavailable, replaced, or cannot connect.
    pub fn connect_vsock_port_expected(
        &self,
        machine_name: &str,
        expected: &VmIncarnation,
        port: u32,
    ) -> Result<std::os::fd::RawFd> {
        self.machine_manager
            .connect_vsock_port_expected(machine_name, expected, port)
            .map_err(CoreError::from)
    }

    /// Resolves a container's filesystem layer directories (guest paths)
    /// from containerd snapshot metadata in the System VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the System VM is not running, the agent is
    /// unreachable, or the container has no snapshot.
    pub async fn container_fs_paths(&self, container_id: &str) -> Result<ContainerFsPathsResponse> {
        let mut agent = self.connect_system_agent().await?;
        if agent.is_blocking() {
            let id = container_id.to_string();
            tokio::task::spawn_blocking(move || agent.container_fs_paths_blocking(&id))
                .await
                .map_err(|e| CoreError::Vm(format!("container fs paths task panicked: {e}")))?
                .map_err(CoreError::from)
        } else {
            agent
                .container_fs_paths(container_id)
                .await
                .map_err(CoreError::from)
        }
    }

    /// Resolves an image's layer directories (guest paths) from its top
    /// layer chain ID via containerd snapshot metadata in the System VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the System VM is not running, the agent is
    /// unreachable, or the image's snapshot chain is absent.
    pub async fn image_fs_paths(&self, top_chain_id: &str) -> Result<ImageFsPathsResponse> {
        let mut agent = self.connect_system_agent().await?;
        if agent.is_blocking() {
            let id = top_chain_id.to_string();
            tokio::task::spawn_blocking(move || agent.image_fs_paths_blocking(&id))
                .await
                .map_err(|e| CoreError::Vm(format!("image fs paths task panicked: {e}")))?
                .map_err(CoreError::from)
        } else {
            agent
                .image_fs_paths(top_chain_id)
                .await
                .map_err(CoreError::from)
        }
    }

    /// Starts the native Kubernetes cluster in the default VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the VM cannot be started or the guest request fails.
    pub async fn start_kubernetes(&self) -> Result<KubernetesStartResponse> {
        let endpoint = self.kubernetes_host_endpoint()?;
        self.vm_lifecycle.ensure_ready().await?;
        let mut agent = self.get_agent(DEFAULT_MACHINE_NAME)?;
        let mut response = agent.start_kubernetes().await?;
        response.endpoint = host_endpoint(endpoint.port);
        self.vm_lifecycle
            .set_kubernetes_hold(response.running)
            .await;
        Ok(response)
    }

    /// Stops the native Kubernetes cluster in the default VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest request fails.
    pub async fn stop_kubernetes(&self) -> Result<KubernetesStopResponse> {
        self.kubernetes_host_endpoint()?;
        if !self.vm_lifecycle.is_running().await {
            self.release_kubernetes().await;
            return Ok(KubernetesStopResponse {
                stopped: true,
                detail: "k3s already stopped".to_string(),
                ..Default::default()
            });
        }

        let mut agent = self.get_agent(DEFAULT_MACHINE_NAME)?;
        let response = agent.stop_kubernetes().await?;
        self.release_kubernetes().await;
        Ok(response)
    }

    /// Deletes the native Kubernetes cluster state in the default VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest request fails.
    pub async fn delete_kubernetes(&self) -> Result<KubernetesDeleteResponse> {
        self.kubernetes_host_endpoint()?;
        self.vm_lifecycle.ensure_ready().await?;
        let mut agent = self.get_agent(DEFAULT_MACHINE_NAME)?;
        let response = agent.delete_kubernetes().await?;
        self.release_kubernetes().await;
        Ok(response)
    }

    /// Records that the cluster is gone: drops the lifecycle hold, then
    /// closes the LoadBalancer listeners, in that order, so a reconcile that
    /// raced the stop finds the hold released and cannot reopen them.
    async fn release_kubernetes(&self) {
        self.vm_lifecycle.set_kubernetes_hold(false).await;
        self.close_kubernetes_load_balancers().await;
    }

    /// Subscribes to whether the daemon believes Kubernetes runs (the
    /// lifecycle's Kubernetes hold).
    #[must_use]
    pub fn subscribe_kubernetes_hold(&self) -> watch::Receiver<bool> {
        self.vm_lifecycle.subscribe_kubernetes_hold()
    }

    /// Returns Kubernetes cluster status for the default VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest request fails while the VM is running.
    pub async fn kubernetes_status(&self) -> Result<KubernetesStatusResponse> {
        let endpoint = host_endpoint(self.kubernetes_host_endpoint()?.port);
        if !self.vm_lifecycle.is_running().await {
            return Ok(KubernetesStatusResponse {
                running: false,
                api_ready: false,
                endpoint,
                detail: "default vm not running".to_string(),
                services: vec![ServiceStatus {
                    name: "k3s".to_string(),
                    status: "not_ready".to_string(),
                    detail: "default vm not running".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }

        let mut agent = self.get_agent(DEFAULT_MACHINE_NAME)?;
        let mut response = agent.get_kubernetes_status().await?;
        response.endpoint = endpoint;
        if response.running {
            self.vm_lifecycle.set_kubernetes_hold(true).await;
        } else {
            self.release_kubernetes().await;
        }
        response.host_ports = self.kubernetes_host_ports().await?;
        Ok(response)
    }

    /// Returns the ArcBox-managed kubeconfig payload for the default VM.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest request fails.
    pub async fn kubernetes_kubeconfig(&self) -> Result<KubernetesKubeconfigResponse> {
        let endpoint = self.kubernetes_host_endpoint()?;
        self.vm_lifecycle.ensure_ready().await?;
        let mut agent = self.get_agent(DEFAULT_MACHINE_NAME)?;
        let mut response = agent.get_kubeconfig().await?;
        let host_endpoint = host_endpoint(endpoint.port);
        response.kubeconfig =
            rewrite_kubeconfig(&response.kubeconfig, &host_endpoint, &endpoint.context_name);
        response.context_name.clone_from(&endpoint.context_name);
        response.endpoint = host_endpoint;
        Ok(response)
    }

    /// Stops every running macOS guest, logging any per-machine failures.
    ///
    /// macOS VM operations are `!Send` (ObjC handles + the VM dispatch queue held
    /// across await), so they are driven on a transient current-thread runtime inside
    /// `spawn_blocking` — the same pattern the gRPC machine handlers use.
    #[cfg(target_os = "macos")]
    async fn shutdown_macos_guests(&self) {
        let manager = Arc::clone(&self.mac_machine_manager);
        let joined =
            tokio::task::spawn_blocking(
                move || match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(manager.stop_all()),
                    Err(e) => vec![(String::from("<all>"), CoreError::from(e))],
                },
            )
            .await;
        match joined {
            Ok(errors) => {
                for (name, e) in errors {
                    tracing::warn!("Failed to stop macOS guest {}: {}", name, e);
                }
            }
            Err(e) => tracing::warn!("macOS guest shutdown task failed to join: {}", e),
        }
    }

    /// Shuts down the runtime gracefully.
    ///
    /// # Errors
    ///
    /// Returns an error if shutdown fails.
    pub async fn shutdown(&self) -> Result<()> {
        self.close_host_network_admission();
        tracing::info!("ArcBox runtime shutting down");
        let recovery_closed = self.close_storage_recovery().await;

        // 1. Stop all active host port forwarders.
        self.clear_host_network_for_shutdown().await;

        // 2. Shutdown VM lifecycle manager (gracefully stops default VM).
        if matches!(recovery_closed, Ok(false))
            && let Err(e) = self.vm_lifecycle.shutdown().await
        {
            tracing::warn!("Failed to shutdown VM lifecycle manager: {}", e);
        }

        // 3. Stop any remaining machines/VMs (non-default VMs).
        let machines = self.machine_manager.list();
        for machine in machines {
            if machine.state == MachineState::Running && machine.name != DEFAULT_MACHINE_NAME {
                tracing::debug!("Stopping machine {}", machine.name);
                let stop_result = self.machine_manager.stop(
                    &machine.name,
                    Some(Duration::from_secs(
                        arcbox_constants::timeouts::HOST_SHUTDOWN_TIMEOUT_SECS,
                    )),
                );

                match stop_result {
                    Ok(()) => {
                        tracing::info!("Machine {} stopped", machine.name);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to stop machine {}: {}", machine.name, e);
                    }
                }
            }
        }

        // 4. Stop any running macOS guests (separate manager from Linux machines).
        #[cfg(target_os = "macos")]
        self.shutdown_macos_guests().await;

        // 5. Stop network manager.
        if let Err(e) = self.network_manager.stop() {
            tracing::warn!("Failed to stop network manager: {}", e);
        }

        tracing::info!("ArcBox runtime shutdown complete");
        recovery_closed.map(|_| ())
    }

    /// Shuts down the runtime forcefully.
    ///
    /// # Errors
    ///
    /// Returns an error if shutdown fails.
    pub async fn shutdown_force(&self) -> Result<()> {
        self.close_host_network_admission();
        tracing::warn!("ArcBox runtime force shutdown");
        let recovery_closed = self.close_storage_recovery().await;

        self.clear_host_network_for_shutdown().await;

        // Force stop VM lifecycle manager (immediate VM termination).
        if matches!(recovery_closed, Ok(false))
            && let Err(e) = self.vm_lifecycle.force_stop().await
        {
            tracing::warn!("Failed to force stop VM lifecycle manager: {}", e);
        }

        // Force stop any remaining machines (non-default VMs).
        let machines = self.machine_manager.list();
        for machine in machines {
            if machine.state == MachineState::Running && machine.name != DEFAULT_MACHINE_NAME {
                tracing::debug!("Force stopping machine {}", machine.name);
                let _ = self.machine_manager.stop(&machine.name, None);
            }
        }

        // Stop any running macOS guests (separate manager from Linux machines).
        #[cfg(target_os = "macos")]
        self.shutdown_macos_guests().await;

        // Stop network manager.
        let _ = self.network_manager.stop();

        tracing::info!("ArcBox runtime force shutdown complete");
        recovery_closed.map(|_| ())
    }

    /// Gets the VM's IP address from machine state, falling back to the
    /// default NAT IP when the address is not known yet.
    #[cfg(not(target_os = "macos"))]
    fn guest_ip_for_machine(&self, machine_name: &str) -> Ipv4Addr {
        let ip = self
            .machine_manager
            .get(machine_name)
            .and_then(|m| m.ip_address)
            .and_then(|raw| raw.parse::<Ipv4Addr>().ok());

        if let Some(ip) = ip {
            return ip;
        }

        tracing::debug!(
            machine = machine_name,
            fallback = %DEFAULT_GUEST_IP,
            "machine IP unavailable, using default guest NAT IP"
        );
        DEFAULT_GUEST_IP
    }

    /// Starts port forwarding for a container from externally-provided bindings.
    ///
    /// On macOS, uses `InboundListenerManager` with L2 frame injection through
    /// the socketpair. On other platforms, falls back to `PortForwarder`.
    ///
    /// # Errors
    ///
    /// Returns an error if listeners fail to bind.
    pub async fn start_port_forwarding_for(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)], // (host_ip, host_port, container_port, protocol)
    ) -> Result<()> {
        let _commit = self.host_network.commit.lock().await;
        self.begin_host_network_write()?;
        self.start_port_forwarding_raw(machine_name, container_id, bindings)
            .await
    }

    async fn start_port_forwarding_raw(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
    ) -> Result<()> {
        if bindings.is_empty() {
            self.stop_port_forwarding_raw(container_id).await;
            return Ok(());
        }

        #[cfg(target_os = "macos")]
        {
            self.start_port_forwarding_macos(machine_name, container_id, bindings)
                .await
        }

        #[cfg(not(target_os = "macos"))]
        {
            let expected = self.machine_manager.network_incarnation(machine_name)?;
            self.start_port_forwarding_fallback(machine_name, container_id, bindings, &expected)
                .await
        }
    }

    /// macOS: add inbound rules via the machine's `InboundListenerManager`.
    #[cfg(target_os = "macos")]
    async fn start_port_forwarding_macos(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
    ) -> Result<()> {
        let expected = self.machine_manager.network_incarnation(machine_name)?;
        self.start_port_forwarding_with_incarnation(machine_name, container_id, bindings, &expected)
            .await
    }

    #[cfg(target_os = "macos")]
    async fn adopt_machine_inbound_manager(
        &self,
        machine_name: &str,
        expected: &VmIncarnation,
    ) -> Result<()> {
        self.adopt_inbound_listener_manager(machine_name, || {
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            #[cfg(any(test, feature = "test-support"))]
            if self.has_network_fixture() {
                return Ok(None);
            }
            Ok(self
                .machine_manager
                .take_inbound_listener_manager(machine_name, expected)?
                .map(|manager| (expected.clone(), manager)))
        })
        .await
    }

    #[cfg(target_os = "macos")]
    async fn start_port_forwarding_with_incarnation(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
        expected: &VmIncarnation,
    ) -> Result<()> {
        self.adopt_machine_inbound_manager(machine_name, expected)
            .await?;
        let result = self
            .start_port_forwarding_inbound(machine_name, container_id, bindings, expected)
            .await;
        if let Err(error) = result {
            self.stop_inbound_rules(container_id, Some((machine_name, expected)))
                .await
                .map_err(|cleanup| {
                    CoreError::invalid_state(format!("{error}; port cleanup failed: {cleanup}"))
                })?;
            return Err(error);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    async fn reconcile_port_forwarding_with_incarnation(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
        expected: &VmIncarnation,
        backoff: &mut host_network::BindBackoffTracker,
        now: tokio::time::Instant,
    ) -> Result<Vec<host_network::BindKey>> {
        self.adopt_machine_inbound_manager(machine_name, expected)
            .await?;
        self.sync_port_forwarding_inbound(
            machine_name,
            container_id,
            bindings,
            expected,
            InboundSyncMode::Reconcile { backoff, now },
        )
        .await
    }

    #[cfg(target_os = "macos")]
    async fn start_port_forwarding_inbound(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
        expected: &VmIncarnation,
    ) -> Result<()> {
        self.sync_port_forwarding_inbound(
            machine_name,
            container_id,
            bindings,
            expected,
            InboundSyncMode::Strict,
        )
        .await
        .map(|_| ())
    }

    #[cfg(target_os = "macos")]
    async fn sync_port_forwarding_inbound(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
        expected: &VmIncarnation,
        mut mode: InboundSyncMode<'_>,
    ) -> Result<Vec<host_network::BindKey>> {
        let unspecified = self.config.docker.default_publish_address();
        let mut planned_rules = Vec::new();
        for (host_ip_str, host_port, container_port, protocol) in bindings {
            let proto = match protocol.to_lowercase().as_str() {
                "udp" => InboundProtocol::Udp,
                _ => InboundProtocol::Tcp,
            };
            let Some(host_ip) = resolve_bind_ip(host_ip_str, unspecified) else {
                tracing::warn!(
                    "Skipping inbound rule: invalid HostIp '{}' for port {}:{}",
                    host_ip_str,
                    host_port,
                    protocol,
                );
                continue;
            };
            let rule = (host_ip, *host_port, *container_port, proto);
            if !planned_rules.contains(&rule) {
                planned_rules.push(rule);
            }
        }
        let desired_keys: Vec<_> = planned_rules
            .iter()
            .map(
                |(host_ip, host_port, container_port, protocol)| host_network::BindKey {
                    container_id: container_id.to_owned(),
                    host_ip: *host_ip,
                    host_port: *host_port,
                    container_port: *container_port,
                    protocol: (*protocol).into(),
                },
            )
            .collect();
        {
            let rules = self.inbound_rules.read().await;
            let listeners = self.inbound_listeners.read().await;
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            if rules.get(container_id).is_some_and(|(machine, installed)| {
                machine == machine_name
                    && installed.len() == planned_rules.len()
                    && planned_rules.iter().all(|rule| installed.contains(rule))
                    && listeners.get(machine_name).is_some_and(|slot| {
                        slot.incarnation == *expected
                            && installed.iter().all(|(ip, port, _, protocol)| {
                                slot.current.has_rule(*ip, *port, *protocol)
                            })
                    })
            }) {
                if let InboundSyncMode::Reconcile { backoff, .. } = &mut mode {
                    backoff.clear_container(container_id);
                }
                return Ok(desired_keys);
            }
        }

        // Remove only rules that are obsolete, changed destination port, or have
        // an exited listener task (which would otherwise keep its key in
        // `InboundListenerManager` and collide with `add_rule`), while preserving
        // already-healthy unchanged listeners untouched.
        let stale_rules: Vec<(Ipv4Addr, u16, u16, InboundProtocol)> = {
            let rules = self.inbound_rules.read().await;
            let listeners = self.inbound_listeners.read().await;
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            if let Some((machine, installed)) = rules.get(container_id) {
                if machine != machine_name
                    || !listeners
                        .get(machine_name)
                        .is_some_and(|slot| slot.incarnation == *expected)
                {
                    return Err(CoreError::Machine(
                        "inbound listener incarnation changed".into(),
                    ));
                }
                let slot = &listeners[machine_name];
                installed
                    .iter()
                    .copied()
                    .filter(|rule @ (ip, host_port, _, protocol)| {
                        !planned_rules.contains(rule)
                            || !slot.current.has_rule(*ip, *host_port, *protocol)
                    })
                    .collect()
            } else {
                Vec::new()
            }
        };

        let mut freed_ports = Vec::new();
        for stale @ (ip, host_port, _, protocol) in stale_rules {
            let mut rules_guard = self.inbound_rules.write().await;
            let mut listeners_guard = self.inbound_listeners.write().await;
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            let Some(slot) = listeners_guard.get_mut(machine_name) else {
                return Err(CoreError::Machine(
                    "inbound listener incarnation changed".into(),
                ));
            };
            if slot.incarnation != *expected {
                return Err(CoreError::Machine(
                    "inbound listener incarnation changed".into(),
                ));
            }
            slot.finish_retiring().await;
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            slot.current.remove_rule(ip, host_port, protocol).await;
            if let Some((_, installed)) = rules_guard.get_mut(container_id) {
                installed.retain(|rule| rule != &stale);
                if installed.is_empty() {
                    rules_guard.remove(container_id);
                }
            }
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            freed_ports.push((host_port, protocol.into()));
        }
        if let InboundSyncMode::Reconcile { backoff, now } = &mut mode {
            backoff.reset_ports(&freed_ports, *now);
        }

        let mut active_count = 0usize;
        let mut bind_errors: Vec<String> = Vec::new();
        for (rule, key) in planned_rules.into_iter().zip(desired_keys.iter().cloned()) {
            let (host_ip, host_port, container_port, protocol) = rule;
            {
                let rules_guard = self.inbound_rules.read().await;
                let listeners_guard = self.inbound_listeners.read().await;
                self.with_host_network_incarnation(machine_name, expected, || ())?;
                let already_live =
                    rules_guard
                        .get(container_id)
                        .is_some_and(|(machine, installed)| {
                            machine == machine_name
                                && installed.contains(&rule)
                                && listeners_guard.get(machine_name).is_some_and(|slot| {
                                    slot.incarnation == *expected
                                        && slot.current.has_rule(host_ip, host_port, protocol)
                                })
                        });
                if already_live {
                    if let InboundSyncMode::Reconcile { backoff, .. } = &mut mode {
                        backoff.record_success(&key);
                    }
                    active_count += 1;
                    continue;
                }
            }

            if let InboundSyncMode::Reconcile { backoff, now } = &mode
                && backoff.deferred_until(&key, *now).is_some()
            {
                continue;
            }

            // Hold the ownership map before the listener map. Once add_rule
            // returns there is no await before recording ownership, so
            // cancellation cannot leave a live listener undiscoverable.
            let mut rules_guard = self.inbound_rules.write().await;
            let mut listeners_guard = self.inbound_listeners.write().await;
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            let slot = listeners_guard.get_mut(machine_name).ok_or_else(|| {
                CoreError::Machine(format!(
                    "inbound listener manager not available for machine '{machine_name}'",
                ))
            })?;
            if slot.incarnation != *expected {
                return Err(CoreError::Machine(
                    "inbound listener incarnation changed".into(),
                ));
            }
            slot.finish_retiring().await;
            self.with_host_network_incarnation(machine_name, expected, || ())?;
            match slot
                .current
                .add_rule(host_ip, host_port, container_port, protocol)
                .await
            {
                Ok(_) => {
                    let authority = rules_guard
                        .entry(container_id.to_owned())
                        .or_insert_with(|| (machine_name.to_owned(), Vec::new()));
                    debug_assert_eq!(authority.0, machine_name);
                    authority.1.push(rule);
                    self.with_host_network_incarnation(machine_name, expected, || ())?;
                    if let InboundSyncMode::Reconcile { backoff, .. } = &mut mode {
                        backoff.record_and_log_recovery(&key);
                    }
                    active_count += 1;
                }
                Err(e) => {
                    self.with_host_network_incarnation(machine_name, expected, || ())?;
                    match &mut mode {
                        InboundSyncMode::Strict => {
                            tracing::warn!(
                                "Failed to bind inbound port {}:{}:{:?}: {}",
                                host_ip,
                                host_port,
                                protocol,
                                e,
                            );
                            bind_errors.push(format!("{host_ip}:{host_port}/{protocol:?}: {e}"));
                        }
                        InboundSyncMode::Reconcile { backoff, now } => {
                            backoff.record_and_log_failure(key, &e, *now);
                        }
                    }
                }
            }
        }

        // Surface a total bind failure for strict callers (sandbox expose,
        // direct container start, Kubernetes LB) instead of reporting success.
        // Snapshot reconciliation isolates bind errors per binding with backoff.
        if matches!(mode, InboundSyncMode::Strict) && active_count == 0 && !bindings.is_empty() {
            self.stop_inbound_rules(container_id, Some((machine_name, expected)))
                .await?;
            return Err(CoreError::Machine(format!(
                "no requested port could be bound: {}",
                bind_errors.join("; ")
            )));
        }

        Ok(desired_keys)
    }

    /// Non-macOS fallback reconciliation: differentially syncs rules on `PortForwarder`,
    /// isolating per-binding bind failures into `backoff`.
    #[cfg(not(target_os = "macos"))]
    async fn reconcile_port_forwarding_fallback(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
        expected: &VmIncarnation,
        backoff: &mut host_network::BindBackoffTracker,
        now: tokio::time::Instant,
    ) -> Result<Vec<host_network::BindKey>> {
        let guest_ip = self.guest_ip_for_machine(machine_name);
        let unspecified = self.config.docker.default_publish_address();
        let mut desired_rules = Vec::new();
        let mut desired_keys = Vec::new();
        for (host_ip_str, host_port, container_port, protocol) in bindings {
            let Some(host_ip) = resolve_bind_ip(host_ip_str, unspecified) else {
                tracing::warn!(
                    "Skipping port forward rule: invalid HostIp '{}' for port {}:{}",
                    host_ip_str,
                    host_port,
                    protocol,
                );
                continue;
            };
            let host_addr = SocketAddr::V4(SocketAddrV4::new(host_ip, *host_port));
            let guest_addr = SocketAddr::V4(SocketAddrV4::new(guest_ip, *container_port));
            let rule = match protocol.to_lowercase().as_str() {
                "udp" => PortForwardRule::udp(host_addr, guest_addr),
                _ => PortForwardRule::tcp(host_addr, guest_addr),
            };
            if !desired_rules.contains(&rule) {
                desired_keys.push(host_network::BindKey {
                    container_id: container_id.to_owned(),
                    host_ip,
                    host_port: *host_port,
                    container_port: *container_port,
                    protocol: rule.protocol.into(),
                });
                desired_rules.push(rule);
            }
        }

        let mut forwarders = self.port_forwarders.write().await;
        self.with_host_network_incarnation(machine_name, expected, || ())?;
        let before_ports: Vec<(u16, host_network::BindProtocol)> =
            if let Some(existing) = forwarders.get(container_id) {
                existing
                    .bound_ports()
                    .await
                    .into_iter()
                    .map(|(port, proto)| (port, proto.into()))
                    .collect()
            } else {
                Vec::new()
            };
        let forwarder = forwarders.entry(container_id.to_owned()).or_default();
        let key_for = |rule: &PortForwardRule| -> host_network::BindKey {
            let host_ip = match rule.host_addr {
                SocketAddr::V4(v4) => *v4.ip(),
                SocketAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
            };
            host_network::BindKey {
                container_id: container_id.to_owned(),
                host_ip,
                host_port: rule.host_addr.port(),
                container_port: rule.guest_addr.port(),
                protocol: rule.protocol.into(),
            }
        };
        let outcome = forwarder
            .reconcile_rules(desired_rules, |rule| {
                backoff.deferred_until(&key_for(rule), now).is_some()
            })
            .await;
        if let Err(error) = self.with_host_network_incarnation(machine_name, expected, || ()) {
            forwarder.stop().await;
            forwarders.remove(container_id);
            return Err(error);
        }
        let after_ports: Vec<(u16, host_network::BindProtocol)> = forwarder
            .bound_ports()
            .await
            .into_iter()
            .map(|(port, proto)| (port, proto.into()))
            .collect();
        if forwarder.active_count().await == 0 {
            forwarders.remove(container_id);
        }
        drop(forwarders);

        let freed: Vec<_> = before_ports
            .into_iter()
            .filter(|port| !after_ports.contains(port))
            .collect();
        backoff.reset_ports(&freed, now);
        for rule in &outcome.active_rules {
            backoff.record_and_log_recovery(&key_for(rule));
        }
        for (rule, error) in &outcome.failed_rules {
            backoff.record_and_log_failure(key_for(rule), error, now);
        }
        Ok(desired_keys)
    }

    /// Non-macOS fallback: use PortForwarder with direct TCP/UDP connect.
    #[cfg(not(target_os = "macos"))]
    async fn start_port_forwarding_fallback(
        &self,
        machine_name: &str,
        container_id: &str,
        bindings: &[(String, u16, u16, String)],
        expected: &VmIncarnation,
    ) -> Result<()> {
        let guest_ip = self.guest_ip_for_machine(machine_name);
        let unspecified = self.config.docker.default_publish_address();
        let mut forwarder = PortForwarder::new();

        for (host_ip_str, host_port, container_port, protocol) in bindings {
            let Some(host_ip) = resolve_bind_ip(host_ip_str, unspecified) else {
                tracing::warn!(
                    "Skipping port forward rule: invalid HostIp '{}' for port {}:{}",
                    host_ip_str,
                    host_port,
                    protocol,
                );
                continue;
            };

            let host_addr = SocketAddr::V4(SocketAddrV4::new(host_ip, *host_port));
            let guest_addr = SocketAddr::V4(SocketAddrV4::new(guest_ip, *container_port));

            let rule = match protocol.to_lowercase().as_str() {
                "udp" => PortForwardRule::udp(host_addr, guest_addr),
                _ => PortForwardRule::tcp(host_addr, guest_addr),
            };

            forwarder.add_rule(rule);
            tracing::info!(
                "Port forward rule added: {} -> {} ({})",
                host_addr,
                guest_addr,
                protocol
            );
        }

        let mut forwarders = self.port_forwarders.write().await;
        self.with_host_network_incarnation(machine_name, expected, || ())?;
        let unchanged = forwarders.get(container_id).is_some_and(|installed| {
            installed.rules().len() == forwarder.rules().len()
                && forwarder
                    .rules()
                    .iter()
                    .all(|rule| installed.rules().contains(rule))
        });
        if !unchanged {
            if let Some(installed) = forwarders.get_mut(container_id) {
                installed.stop().await;
                self.with_host_network_incarnation(machine_name, expected, || ())?;
            }
            forwarders.insert(container_id.to_string(), forwarder);
        }
        let result = forwarders
            .get_mut(container_id)
            .expect("forwarder retained or inserted")
            .start()
            .await
            .map_err(CoreError::from)
            .and_then(|()| self.with_host_network_incarnation(machine_name, expected, || ()));
        if let Err(error) = result {
            if let Some(forwarder) = forwarders.get_mut(container_id) {
                forwarder.stop().await;
            }
            forwarders.remove(container_id);
            return Err(error);
        }

        Ok(())
    }

    /// Stops port forwarding for a container by its string ID.
    pub async fn stop_port_forwarding_by_id(&self, container_id: &str) {
        let _commit = self.host_network.commit.lock().await;
        self.invalidate_host_network_snapshot();
        self.stop_port_forwarding_raw(container_id).await;
    }

    async fn stop_port_forwarding_raw(&self, container_id: &str) {
        #[cfg(target_os = "macos")]
        {
            self.stop_inbound_rules(container_id, None)
                .await
                .expect("unconditional cleanup cannot reject an incarnation");
        }

        #[cfg(not(target_os = "macos"))]
        {
            let mut forwarders = self.port_forwarders.write().await;
            if let Some(forwarder) = forwarders.get_mut(container_id) {
                forwarder.stop().await;
                // Cancellation during stop leaves the forwarder discoverable
                // for the next cleanup pass.
                forwarders.remove(container_id);
                tracing::debug!("Stopped port forwarding for container {}", container_id);
            }
        }
    }

    /// Binds the host listener half of a sandbox port exposure.
    ///
    /// The guest half (reserved-port DNAT to the sandbox IP) is installed by
    /// the agent; this forwards `host_port` into the guest relay port using
    /// the same machinery as published container ports. Listeners are keyed
    /// per exposure so `unexpose_sandbox_port` removes exactly one mapping.
    pub async fn expose_sandbox_port(
        &self,
        machine_name: &str,
        exposure: &SandboxPortExposure,
    ) -> Result<()> {
        let _commit = self.host_network.commit.lock().await;
        self.begin_host_network_write()?;
        let key = Self::sandbox_port_key(
            &exposure.sandbox_id,
            exposure.sandbox_port,
            &exposure.protocol,
        );
        // Bind the exposed port on loopback only. A sandbox runs untrusted
        // code; unlike published container ports (which intentionally bind all
        // interfaces), a sandbox port must not be reachable from the LAN. The
        // proto/docs/CLI all promise "localhost".
        self.start_port_forwarding_raw(
            machine_name,
            &key,
            &[(
                "127.0.0.1".to_owned(),
                exposure.host_port,
                exposure.guest_port,
                exposure.protocol.clone(),
            )],
        )
        .await?;
        self.sandbox_port_keys
            .write()
            .await
            .entry(exposure.sandbox_id.clone())
            .or_default()
            .push(key);
        Ok(())
    }

    /// Removes the host listener of one sandbox port exposure.
    pub async fn unexpose_sandbox_port(&self, sandbox_id: &str, sandbox_port: u16, protocol: &str) {
        let _commit = self.host_network.commit.lock().await;
        self.invalidate_host_network_snapshot();
        let key = Self::sandbox_port_key(sandbox_id, sandbox_port, protocol);
        self.stop_port_forwarding_raw(&key).await;
        if let Some(keys) = self.sandbox_port_keys.write().await.get_mut(sandbox_id) {
            keys.retain(|k| k != &key);
        }
    }

    /// Snapshots one sandbox's authoritative host listeners if cleanup has not raced.
    pub async fn sandbox_port_mappings_if_unchanged(
        &self,
        sandbox_id: &str,
        expected_generation: u64,
    ) -> Option<Vec<SandboxPortMapping>> {
        let host_state = self.sandbox_host_state.lock().await;
        if *host_state != expected_generation {
            return None;
        }
        let mut mappings = Vec::new();

        #[cfg(target_os = "macos")]
        for (key, (_, rules)) in self.inbound_rules.read().await.iter() {
            let Some((owner, sandbox_port)) = Self::sandbox_port_key_parts(key) else {
                continue;
            };
            if owner != sandbox_id {
                continue;
            }
            mappings.extend(
                rules
                    .iter()
                    .map(|(_, host_port, _, protocol)| SandboxPortMapping {
                        sandbox_port,
                        host_port: *host_port,
                        protocol: match protocol {
                            InboundProtocol::Tcp => SandboxPortProtocol::Tcp,
                            InboundProtocol::Udp => SandboxPortProtocol::Udp,
                        },
                    }),
            );
        }

        #[cfg(not(target_os = "macos"))]
        for (key, forwarder) in self.port_forwarders.read().await.iter() {
            let Some((owner, sandbox_port)) = Self::sandbox_port_key_parts(key) else {
                continue;
            };
            if owner != sandbox_id {
                continue;
            }
            mappings.extend(forwarder.rules().iter().map(|rule| SandboxPortMapping {
                sandbox_port,
                host_port: rule.host_addr.port(),
                protocol: match rule.protocol {
                    arcbox_net::port_forward::Protocol::Tcp => SandboxPortProtocol::Tcp,
                    arcbox_net::port_forward::Protocol::Udp => SandboxPortProtocol::Udp,
                },
            }));
        }

        mappings.sort_unstable_by_key(|mapping| {
            (mapping.sandbox_port, mapping.protocol, mapping.host_port)
        });
        drop(host_state);
        Some(mappings)
    }

    /// Removes every host listener a sandbox owns (Stop/Remove teardown).
    pub async fn remove_sandbox_ports(&self, sandbox_id: &str) {
        let _commit = self.host_network.commit.lock().await;
        self.invalidate_host_network_snapshot();
        let mut keys: HashSet<String> = self
            .sandbox_port_keys
            .read()
            .await
            .get(sandbox_id)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        keys.extend(self.sandbox_authority_keys(sandbox_id).await);
        for key in keys {
            self.stop_port_forwarding_raw(&key).await;
        }
        self.sandbox_port_keys.write().await.remove(sandbox_id);
    }

    /// Returns the canonical sandbox name, validated before provisioning.
    ///
    /// # Errors
    /// Returns an error if the sandbox ID cannot form a DNS name.
    pub fn sandbox_dns_name(&self, sandbox_id: &str) -> Result<arcbox_constants::dns::Domain> {
        arcbox_dns::claims::ResourceScope::Sandbox
            .name(sandbox_id, &self.config.network.dns_domain)
            .map_err(CoreError::config)
    }

    /// Register a sandbox hostname and remember its ownership independently
    /// from Docker container DNS state.
    ///
    /// # Errors
    /// Returns an error if the DNS name is invalid or host networking admission is closed.
    pub async fn register_sandbox_dns(&self, sandbox_id: &str, ip: IpAddr) -> Result<()> {
        let name = self.sandbox_dns_name(sandbox_id)?;
        let _commit = self.host_network.commit.lock().await;
        self.begin_host_network_write()?;
        self.register_dns_raw(
            &Self::sandbox_dns_owner(sandbox_id),
            &[name.to_string()],
            ip,
        );
        self.sandbox_dns_ids
            .write()
            .await
            .insert(sandbox_id.to_owned());
        Ok(())
    }

    /// Register stable host aliases through the same ownership table as
    /// containers and sandboxes.
    ///
    /// # Errors
    /// Returns an error when host networking admission is closed.
    pub async fn register_host_dns(&self, hostnames: &[String], ip: IpAddr) -> Result<()> {
        self.register_dns(HOST_DNS_OWNER, hostnames, ip).await
    }

    /// Remove one sandbox's host DNS state.
    pub async fn deregister_sandbox_dns(&self, sandbox_id: &str) {
        let _commit = self.host_network.commit.lock().await;
        self.invalidate_host_network_snapshot();
        self.deregister_dns_by_id_raw(&Self::sandbox_dns_owner(sandbox_id))
            .await;
        self.sandbox_dns_ids.write().await.remove(sandbox_id);
    }

    /// Remove every host listener and DNS entry owned by sandboxes.
    ///
    /// Called during the agent startup handshake before the guest relay
    /// allocator is allowed to serve new exposures.
    pub async fn clear_sandbox_host_state(&self) {
        let _commit = self.host_network.commit.lock().await;
        self.invalidate_host_network_snapshot();
        let mut port_keys = self.all_sandbox_authority_keys().await;
        port_keys.extend(
            self.sandbox_port_keys
                .read()
                .await
                .values()
                .flatten()
                .cloned(),
        );
        for key in port_keys {
            self.stop_port_forwarding_raw(&key).await;
        }

        let dns_owners: Vec<_> = self
            .dns_registry
            .read()
            .expect("DNS registry lock poisoned")
            .owners()
            // The nested location's startup handshake: the host location's
            // sandboxes did not restart with the System VM's agent.
            .filter(|owner| {
                owner
                    .strip_prefix("sandbox:")
                    .is_some_and(|id| !self.owns_host_sandbox(id))
            })
            .map(str::to_owned)
            .collect();
        for owner in dns_owners {
            self.deregister_dns_by_id_raw(&owner).await;
        }
        self.sandbox_port_keys.write().await.clear();
        self.sandbox_dns_ids
            .write()
            .await
            .retain(|id| self.owns_host_sandbox(id));
    }

    fn sandbox_port_key(sandbox_id: &str, sandbox_port: u16, protocol: &str) -> String {
        format!("sandbox:{sandbox_id}:{sandbox_port}/{protocol}")
    }

    fn sandbox_port_key_owner(key: &str) -> Option<&str> {
        Self::sandbox_port_key_parts(key).map(|(owner, _)| owner)
    }

    fn sandbox_port_key_parts(key: &str) -> Option<(&str, u16)> {
        let (sandbox_id, binding) = key.strip_prefix("sandbox:")?.rsplit_once(':')?;
        let (port, protocol) = binding.split_once('/')?;
        let port = port.parse().ok()?;
        (!sandbox_id.is_empty() && !protocol.is_empty()).then_some((sandbox_id, port))
    }

    fn sandbox_dns_owner(sandbox_id: &str) -> String {
        format!("sandbox:{sandbox_id}")
    }

    async fn sandbox_authority_keys(&self, sandbox_id: &str) -> Vec<String> {
        self.all_sandbox_authority_keys()
            .await
            .into_iter()
            .filter(|key| Self::sandbox_port_key_owner(key) == Some(sandbox_id))
            .collect()
    }

    async fn all_sandbox_authority_keys(&self) -> Vec<String> {
        self.listener_owner_keys(|key| Self::sandbox_port_key_owner(key).is_some())
            .await
    }

    /// Owner keys of the live host listeners that `owns` accepts.
    async fn listener_owner_keys(&self, owns: impl Fn(&str) -> bool) -> Vec<String> {
        #[cfg(target_os = "macos")]
        let owners = self.inbound_rules.read().await;
        #[cfg(not(target_os = "macos"))]
        let owners = self.port_forwarders.read().await;
        owners.keys().filter(|key| owns(key)).cloned().collect()
    }

    /// Whether `owner` holds a live host listener.
    async fn has_port_forwarding(&self, owner: &str) -> bool {
        #[cfg(target_os = "macos")]
        let owners = self.inbound_rules.read().await;
        #[cfg(not(target_os = "macos"))]
        let owners = self.port_forwarders.read().await;
        owners.contains_key(owner)
    }

    /// Whether a listener owner key names a Docker container. Sandbox
    /// exposures and Kubernetes LoadBalancer ports own listeners under keys
    /// carrying a prefix a container ID never has.
    fn is_container_owner(key: &str) -> bool {
        Self::sandbox_port_key_owner(key).is_none() && !kubernetes_lb::is_owner_key(key)
    }

    fn is_container_dns_owner(owner: &str) -> bool {
        !owner.starts_with("sandbox:")
            && !owner.starts_with("system:")
            && !owner.starts_with(machine_dns::MACHINE_DNS_OWNER_PREFIX)
    }

    /// Replaces a container's claims from one validated inspect, including address loss.
    ///
    /// # Errors
    /// Returns an error when host networking admission is closed.
    pub async fn register_container_dns(&self, container: &ContainerMetadata) -> Result<()> {
        let _commit = self.host_network.commit.lock().await;
        self.begin_host_network_write()?;
        self.register_container_alias_raw(&container.name, &container.id)
            .await?;
        self.replace_container_dns(container);
        Ok(())
    }

    fn replace_container_dns(&self, container: &ContainerMetadata) {
        self.replace_dns_registration(
            &container.id,
            self.container_dns_claims(container),
            container.primary_ipv4().map(IpAddr::V4),
        );
    }

    fn container_dns_claims(&self, container: &ContainerMetadata) -> Vec<Claim> {
        let claims = container.claims(&self.config.network.dns_domain, "container");
        Self::log_container_dns_warnings(container, &claims.warnings);
        claims.claims
    }

    pub(crate) fn log_container_dns_warnings(container: &ContainerMetadata, warnings: &[String]) {
        for warning in warnings {
            // Docker's auto-generated `adjective_surname` names and Kubernetes
            // pod container names routinely contain underscores, which are not
            // valid RFC 1123 host labels; demote those to debug while keeping
            // custom `dev.arcbox.domains` and Compose service errors at warn.
            if warning.starts_with("container name ") && container.name.contains('_') {
                tracing::debug!(
                    container_id = %container.id,
                    %warning,
                    "container DNS claim rejected"
                );
            } else {
                tracing::warn!(
                    container_id = %container.id,
                    %warning,
                    "container DNS claim rejected"
                );
            }
        }
    }

    /// Registers exact resource names; bare labels also receive the configured domain suffix.
    /// Invalid names are reported individually without discarding other valid claims.
    ///
    /// # Errors
    /// Returns an error when host networking admission is closed.
    pub async fn register_dns(
        &self,
        container_id: &str,
        hostnames: &[String],
        ip: IpAddr,
    ) -> Result<()> {
        let _commit = self.host_network.commit.lock().await;
        self.begin_host_network_write()?;
        self.register_dns_raw(container_id, hostnames, ip);
        Ok(())
    }

    fn register_dns_raw(&self, container_id: &str, hostnames: &[String], ip: IpAddr) {
        let authority = container_id
            .split_once(':')
            .map_or("container", |(kind, _)| kind);
        let mut claims = Vec::new();
        for hostname in hostnames {
            let hostname = hostname.to_ascii_lowercase();
            let qualified = (!hostname.contains('.'))
                .then(|| format!("{hostname}.{}", self.config.network.dns_domain));
            for name in std::iter::once(hostname).chain(qualified) {
                match name.parse() {
                    Ok(name) => claims.push(Claim::exclusive(
                        NamePattern::Exact(name),
                        container_id.into(),
                        authority.into(),
                    )),
                    Err(error) => {
                        tracing::warn!(container_id, %name, %error, "resource DNS claim rejected");
                    }
                }
            }
        }
        self.replace_dns_registration(container_id, claims, Some(ip));
    }

    fn replace_dns_registration(&self, owner: &str, claims: Vec<Claim>, address: Option<IpAddr>) {
        let mut registry = self
            .dns_registry
            .write()
            .expect("DNS registry lock poisoned");
        registry
            .replace(owner.into(), claims, address)
            .expect("runtime claims retain their registration owner");
        self.network_manager.replace_dns_projection(&registry);
    }

    /// Maps canonical container IDs to their current display names for per-container stats.
    pub async fn container_names(&self) -> HashMap<String, String> {
        self.container_aliases
            .read()
            .await
            .iter()
            .map(|(name, id)| (id.clone(), name.clone()))
            .collect()
    }

    /// Replaces a container's unique name so lifecycle calls cannot use its old alias.
    ///
    /// # Errors
    /// Returns an error when host networking admission is closed.
    pub async fn register_container_alias(&self, name: &str, container_id: &str) -> Result<()> {
        let _commit = self.host_network.commit.lock().await;
        self.begin_host_network_write()?;
        self.register_container_alias_raw(name, container_id).await
    }

    async fn register_container_alias_raw(&self, name: &str, container_id: &str) -> Result<()> {
        let mut aliases = self.container_aliases.write().await;
        self.ensure_host_network_open()?;
        aliases.retain(|_, id| id != container_id);
        aliases.insert(name.to_owned(), container_id.to_owned());
        Ok(())
    }

    /// Removes DNS entries for a container by its canonical ID.
    ///
    /// Also drops the container's name aliases — even when no DNS entry was
    /// ever registered (e.g. a container with port forwarding but no IP), so
    /// teardown never leaks alias mappings.
    ///
    /// Shared DNS hostnames (e.g. compose service-level names used by multiple
    /// replicas) are restored to another owner's IP when one owner leaves.
    pub async fn deregister_dns_by_id(&self, container_id: &str) {
        let _commit = self.host_network.commit.lock().await;
        self.invalidate_host_network_snapshot();
        self.deregister_dns_by_id_raw(container_id).await;
    }

    async fn deregister_dns_by_id_raw(&self, container_id: &str) {
        self.container_aliases
            .write()
            .await
            .retain(|_, id| id != container_id);
        self.remove_dns_registration(container_id);
    }

    fn remove_dns_registration(&self, container_id: &str) {
        let mut registry = self
            .dns_registry
            .write()
            .expect("DNS registry lock poisoned");
        if registry.remove(container_id) {
            self.network_manager.replace_dns_projection(&registry);
        }
    }

    /// Returns the set of container IDs that currently hold host-side
    /// networking state (port forwarding, DNS, and/or a name alias).
    ///
    /// Used by the Docker layer's reconciler to detect containers whose host
    /// state outlived the container — e.g. a container that exited without a
    /// `stop`/`kill`/`remove` API call (`--rm`, prune, OOM, a guest-side stop).
    /// Alias-only containers (no published ports, no IP — e.g. `--network
    /// none`) are included so the reconciler reclaims their alias entries too;
    /// otherwise every ephemeral `--rm` run would leak one alias forever.
    pub async fn registered_container_ids(&self) -> std::collections::HashSet<String> {
        let mut ids: std::collections::HashSet<String> = self
            .dns_registry
            .read()
            .expect("DNS registry lock poisoned")
            .owners()
            .filter(|owner| Self::is_container_dns_owner(owner))
            .map(str::to_owned)
            .collect();
        ids.extend(self.container_aliases.read().await.values().cloned());
        ids.extend(self.listener_owner_keys(Self::is_container_owner).await);
        ids
    }

    /// Resolves a container token (name, short ID, or full ID) to the
    /// canonical ID of a container with registered host networking state —
    /// without a guest round-trip.
    ///
    /// Resolution order: exact registered ID, then name alias, then a unique
    /// registered-ID prefix (Docker short IDs). Returns `None` when the token
    /// matches nothing registered — which for teardown means there is nothing
    /// to tear down, and for a DNS refresh means there is nothing to refresh.
    pub async fn resolve_registered_container(&self, token: &str) -> Option<String> {
        let registered = self.registered_container_ids().await;
        if registered.contains(token) {
            return Some(token.to_string());
        }
        if let Some(id) = self.container_aliases.read().await.get(token) {
            return Some(id.clone());
        }
        // Unique-prefix match for Docker short IDs. Require a few characters
        // so a short name can't accidentally prefix-match an unrelated ID.
        if token.len() >= 4 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut matches = registered.iter().filter(|id| id.starts_with(token));
            if let (Some(id), None) = (matches.next(), matches.next()) {
                return Some(id.clone());
            }
        }
        None
    }

    /// Stops all active port forwarders across every machine.
    pub async fn stop_port_forwarding_all(&self) {
        let _commit = self.host_network.commit.lock().await;
        self.invalidate_host_network_snapshot();
        self.stop_port_forwarding_all_raw().await;
    }

    async fn stop_port_forwarding_all_raw(&self) {
        #[cfg(target_os = "macos")]
        {
            let mut rules = self.inbound_rules.write().await;
            let mut guard = self.inbound_listeners.write().await;
            for slot in guard.values_mut() {
                slot.stop_all().await;
            }
            // Clear only after every listener task has terminated.
            guard.clear();
            rules.clear();
        }

        #[cfg(not(target_os = "macos"))]
        {
            let mut forwarders = self.port_forwarders.write().await;
            let ids: Vec<_> = forwarders.keys().cloned().collect();
            for container_id in ids {
                tracing::debug!("Stopping port forwarder for container {}", container_id);
                if let Some(forwarder) = forwarders.get_mut(&container_id) {
                    forwarder.stop().await;
                }
                forwarders.remove(&container_id);
            }
        }
    }
}

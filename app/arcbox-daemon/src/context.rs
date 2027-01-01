//! Shared daemon state threaded through all lifecycle phases.
//!
//! The startup sequence produces progressively richer context types:
//!
//! ```text
//! Startup::prepare_host()          → EarlyContext   (no lock, no runtime)
//! Startup::acquire_daemon_lease()  → DaemonContext  (lock held, no runtime yet)
//! Startup::start_control_plane()   → ControlPlane   (gRPC serving, DNS socket bound)
//! Startup::boot_runtime()          → Arc<Runtime>   (shared host state prepared)
//! ```
//!
//! This encoding makes it a compile error to access the daemon lock
//! before it has been acquired, or to skip the lock phase entirely.

use std::path::PathBuf;
use std::sync::Arc;

use arcbox_api::{SetupState, SharedRuntime};
use arcbox_constants::container_network::ContainerNetwork;
use arcbox_constants::dns::Domain;
use arcbox_constants::paths::{ArcboxProfile, HostLayout, HostMountLayout};
use tokio_util::sync::CancellationToken;

use crate::background_task::BackgroundTask;
use crate::control_plane::Calls;
use crate::dns_service::DnsService;
use crate::startup::{ContainerNetworkLease, DaemonLock};

/// Daemon lock shared between the startup pipeline and `main`.
///
/// Filled by the lease phase; kept alive by [`StartupHandles`] so the
/// flock survives the startup future being dropped on a signal.
pub type SharedDaemonLock = Arc<std::sync::OnceLock<Arc<DaemonLock>>>;

/// Isolated container-network lease shared with the startup interrupt path.
pub type SharedContainerNetworkLease = Arc<std::sync::OnceLock<ContainerNetworkLease>>;

/// Socket path bound by this daemon and shared with startup cleanup paths.
///
/// Filled only after `bind` succeeds (which itself runs after
/// `acquire_daemon_lease`), so interrupted or failed startups remove only
/// sockets this daemon actually bound and never unlink another daemon's socket.
pub type SharedBoundSocket = Arc<std::sync::OnceLock<PathBuf>>;

/// Handles created before the startup pipeline runs and shared with it.
///
/// A shutdown signal can arrive while the pipeline is still building the
/// daemon. `main` holds a clone so the interrupt path can reach whatever
/// the pipeline has published so far: the runtime (for a bounded stop of a
/// VM that keeps booting in its lifecycle tasks even after the startup
/// future is dropped), the cancellation token (for services that are
/// already running), and the daemon lock (dropping the startup future
/// would otherwise release the flock while this process still tears down
/// its VM, letting a concurrent daemon boot into the same resources).
#[derive(Clone)]
pub struct StartupHandles {
    pub shared_runtime: SharedRuntime,
    /// Admits Machine operations after shared host preparation and listener startup.
    pub host_runtime: SharedRuntime,
    /// Filled right after runtime construction, before the VM boots.
    pub early_runtime: SharedRuntime,
    pub setup_state: Arc<SetupState>,
    pub shutdown: CancellationToken,
    pub rpc_calls: Calls,
    /// Filled by the lease phase. Held here (not only in the pipeline's
    /// context) so the exclusive flock lives until process exit even when
    /// the startup future is cancelled mid-flight.
    pub daemon_lock: SharedDaemonLock,
    /// Filled before an isolated VM boots and held through shutdown cleanup.
    pub container_network_lease: SharedContainerNetworkLease,
    /// Filled after `control_plane::bind` succeeds so startup abort paths
    /// remove the gRPC socket this daemon bound.
    pub bound_grpc_socket: SharedBoundSocket,
    /// Filled after `DockerApiServer::bind` succeeds.
    pub bound_docker_socket: SharedBoundSocket,
    pub system_service: BackgroundTask,
    pub resolver_service: BackgroundTask,
    pub dns_service: BackgroundTask,
    pub guest_trust_service: BackgroundTask,
    pub web_index_service: BackgroundTask,
    pub tls_signer: BackgroundTask,
    pub machine_web_service: BackgroundTask,
    pub https_access_service: BackgroundTask,
    pub kubernetes_lb_service: BackgroundTask,
}

impl StartupHandles {
    pub fn new(setup_state: Arc<SetupState>) -> Self {
        Self {
            shared_runtime: Arc::new(std::sync::OnceLock::new()),
            host_runtime: Arc::new(std::sync::OnceLock::new()),
            early_runtime: Arc::new(std::sync::OnceLock::new()),
            setup_state,
            shutdown: CancellationToken::new(),
            rpc_calls: Calls::default(),
            daemon_lock: Arc::new(std::sync::OnceLock::new()),
            container_network_lease: Arc::new(std::sync::OnceLock::new()),
            bound_grpc_socket: Arc::new(std::sync::OnceLock::new()),
            bound_docker_socket: Arc::new(std::sync::OnceLock::new()),
            system_service: BackgroundTask::default(),
            resolver_service: BackgroundTask::default(),
            dns_service: BackgroundTask::default(),
            guest_trust_service: BackgroundTask::default(),
            web_index_service: BackgroundTask::default(),
            tls_signer: BackgroundTask::default(),
            machine_web_service: BackgroundTask::default(),
            https_access_service: BackgroundTask::default(),
            kubernetes_lb_service: BackgroundTask::default(),
        }
    }
}

/// Pre-lock context produced by the startup pipeline.
///
/// Contains everything needed to start the gRPC SystemService (so
/// clients can observe progress), but the daemon lock has not been
/// acquired yet. Consumed by the daemon lease phase to produce a
/// [`DaemonContext`].
pub struct EarlyContext {
    pub profile: ArcboxProfile,
    pub layout: HostLayout,
    pub shared_runtime: SharedRuntime,
    /// Admits Machine operations after shared host preparation and listener startup.
    pub host_runtime: SharedRuntime,
    /// Filled as soon as the runtime is constructed, before the VM boots.
    /// Serves diagnostics and read-only directories while startup is incomplete.
    pub early_runtime: SharedRuntime,
    pub setup_state: Arc<SetupState>,
    pub shutdown: CancellationToken,
    pub rpc_calls: Calls,
    /// Empty slot the lease phase publishes the acquired lock into.
    pub daemon_lock_slot: SharedDaemonLock,
    /// Slot filled once the selected non-default container CIDR is known.
    pub container_network_lease_slot: SharedContainerNetworkLease,
    pub bound_grpc_socket: SharedBoundSocket,
    pub bound_docker_socket: SharedBoundSocket,
    pub system_service: BackgroundTask,
    pub resolver_service: BackgroundTask,
    pub dns_service: BackgroundTask,
    pub guest_trust_service: BackgroundTask,
    pub web_index_service: BackgroundTask,
    pub tls_signer: BackgroundTask,
    pub machine_web_service: BackgroundTask,
    pub https_access_service: BackgroundTask,
    pub kubernetes_lb_service: BackgroundTask,
    pub dns_domain: Domain,
    /// Explicit DNS port; 0 lets the bound service choose one. `None` binds
    /// the profile's port, falling back to an OS-allocated one when taken.
    pub dns_port: Option<u16>,
    /// Explicit authorization for a non-canonical resolver domain mutation.
    pub install_dns_resolver: bool,
    /// Explicit Kubernetes proxy port; 0 lets the bound service choose one.
    /// `None` preserves the canonical best-effort 16443 listener.
    pub kubernetes_port: Option<u16>,
    pub kubernetes_context: String,
    /// Explicit SSH server port; 0 lets the bound service choose one.
    /// `None` preserves the canonical best-effort 16022 listener.
    pub ssh_port: Option<u16>,
    pub docker_integration: bool,
    /// Mount the guest Docker data export under the host mount root once ready.
    pub mount_nfs: bool,
    /// The host mount root (`~/ArcBox`) and the mount points under it.
    pub host_mounts: HostMountLayout,
    pub vm_args: VmArgs,
}

/// Daemon-wide context available after the exclusive lock is held.
///
/// `daemon_lock` is guaranteed to be valid — there is no construction
/// path that skips lock acquisition.
pub struct DaemonContext {
    pub profile: ArcboxProfile,
    pub layout: HostLayout,
    /// Exclusive lock held for the daemon's lifetime.
    /// Held via RAII — the flock is released when the last clone drops;
    /// `StartupHandles` holds a sibling clone so a cancelled startup
    /// future cannot release it early.
    pub daemon_lock: Arc<DaemonLock>,
    /// System RPC admission, filled after System initialization and endpoint binding.
    pub shared_runtime: SharedRuntime,
    /// Admits Machine operations after shared host preparation and listener startup.
    pub host_runtime: SharedRuntime,
    /// Filled by `init_runtime` right after runtime construction, before
    /// the VM boots, for diagnostics and read-only directories.
    pub early_runtime: SharedRuntime,
    pub setup_state: Arc<SetupState>,
    /// The daemon's private signer for the published root, replaced after recovery or rotation.
    #[cfg(target_os = "macos")]
    pub local_ca: tokio::sync::watch::Sender<Option<Arc<arcbox_local_ca::KeychainAuthority>>>,
    pub shutdown: CancellationToken,
    pub rpc_calls: Calls,
    /// Holds the same-user CIDR lease until shutdown cleanup completes.
    pub container_network_lease_slot: SharedContainerNetworkLease,
    pub bound_grpc_socket: SharedBoundSocket,
    pub bound_docker_socket: SharedBoundSocket,
    pub system_service: BackgroundTask,
    pub resolver_service: BackgroundTask,
    pub dns_service: BackgroundTask,
    pub guest_trust_service: BackgroundTask,
    pub web_index_service: BackgroundTask,
    pub tls_signer: BackgroundTask,
    pub machine_web_service: BackgroundTask,
    pub https_access_service: BackgroundTask,
    pub kubernetes_lb_service: BackgroundTask,
    pub dns_domain: Domain,
    /// Explicit DNS port; `None` binds the profile's port best-effort. The
    /// actual bound port lives in [`ServiceHandles`].
    pub dns_port: Option<u16>,
    /// Explicit authorization for a non-canonical resolver domain mutation.
    pub install_dns_resolver: bool,
    /// Explicit Kubernetes proxy port; `None` uses best-effort port 16443.
    pub kubernetes_port: Option<u16>,
    pub kubernetes_context: String,
    /// Explicit SSH server port; `None` uses best-effort port 16022.
    pub ssh_port: Option<u16>,
    pub docker_integration: bool,
    /// Mount the guest Docker data export under the host mount root once ready.
    pub mount_nfs: bool,
    /// The host mount root (`~/ArcBox`) and the mount points under it.
    pub host_mounts: HostMountLayout,
    pub vm_args: VmArgs,
}

/// VM-related CLI arguments, deferred until `init_runtime`.
pub struct VmArgs {
    pub guest_docker_vsock_port: Option<u32>,
    pub container_cidr: Option<ContainerNetwork>,
    pub kernel: Option<PathBuf>,
    /// `--no-linux-vm`: forces `config.vm.autostart = false` in `init_runtime`.
    pub no_linux_vm: bool,
}

/// Host endpoints owned before the runtime boots.
///
/// The control-plane socket serves the setup stream from this point on. The
/// DNS socket is only bound: a taken explicit port fails startup here, before
/// any VM boots, and the socket is served once the runtime's `NetworkManager`
/// exists. Consumed by `start_runtime_services`.
pub struct ControlPlane {
    pub grpc: tokio::task::JoinHandle<()>,
    pub dns: DnsService,
}

/// Machine host endpoints drained during daemon shutdown.
pub struct ServiceHandles {
    /// Actual UDP port selected by the bound DNS socket.
    pub dns_port: u16,
    pub grpc: tokio::task::JoinHandle<()>,
    /// SSH server task; absent when the best-effort default port was taken.
    pub ssh: Option<tokio::task::JoinHandle<()>>,
}

/// System VM endpoints owned by the retained System startup task.
pub struct SystemServiceHandles {
    pub docker: Option<tokio::task::JoinHandle<()>>,
    pub kubernetes_proxy: Option<tokio::task::JoinHandle<()>>,
    pub route_guard: Option<tokio::task::JoinHandle<()>>,
}

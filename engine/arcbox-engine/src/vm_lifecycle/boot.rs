//! Boot and stop sub-tasks: the slow I/O side of the lifecycle.
//!
//! These run in `tokio::spawn`ed tasks owned by the actor (`actor.rs`), which
//! keeps the actor itself non-blocking so `ForceStop` can preempt at any time.
//! Completion is reported back as an [`InternalEvent`]; the bodies are ports
//! of the pre-actor `start_default_vm` / `wait_for_agent` / `shutdown`.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::error::{EngineError, Result};
use crate::event::Event;
use crate::machine::MachineConfig;
use arcbox_constants::cmdline::{
    CONTAINER_NETWORK_KEY, DEBUG_CONSOLE_KEY, DNS_DOMAIN_KEY, DOCKER_METADATA_DEVICE_KEY,
    GUEST_DOCKER_VSOCK_PORT_KEY, HV_EARLYCON_DIRECTIVE, RUNTIME_GENERATION_KEY,
};
use arcbox_constants::container_network::ContainerNetwork;
use arcbox_constants::devices::DOCKER_METADATA_BLOCK_DEVICE;
use arcbox_constants::dns::Domain;
use arcbox_error::CommonError;

use super::actor::{Completion, InternalEvent, LifecycleShared};
use super::types::{DesiredBoot, machine_drift_reason, metadata_image_filename};
use super::{DOCKER_DATA_IMAGE_SIZE_BYTES, DOCKER_METADATA_IMAGE_SIZE_BYTES, RecoveryAction};

impl LifecycleShared {
    pub(super) async fn run_storage_boot(
        self: Arc<Self>,
        reservation: crate::machine::StorageMaintenance,
        cancelled: tokio_util::sync::CancellationToken,
        timeout: Duration,
        epoch: u64,
        events: &mpsc::UnboundedSender<Completion>,
    ) {
        let name = self.machine_name.clone();
        // Keep the reservation through readiness if the caller cancels its request.
        let start_reservation = reservation.clone();
        let start_cancelled = cancelled.clone();
        let result = async {
            tokio::task::spawn_blocking(move || {
                if start_cancelled.is_cancelled() {
                    return Err(EngineError::Vm("storage recovery boot cancelled".into()));
                }
                start_reservation.start(&name)
            })
            .await
            .map_err(|error| EngineError::Vm(format!("storage recovery start task: {error}")))??;
            self.spawn_route_reconciler();
            self.wait_for_storage_agent(timeout, &cancelled).await?;
            // The readiness handshake already synchronizes the guest clock through Ping.
            if let Err(error) = async {
                let expected = self
                    .machine_manager
                    .network_incarnation(&self.machine_name)?;
                Arc::clone(&self.machine_manager)
                    .record_bridge_address_with_cancel(
                        self.machine_name.clone(),
                        expected,
                        &cancelled,
                    )
                    .await
            }
            .await
            {
                if cancelled.is_cancelled() {
                    return Err(error);
                }
                tracing::warn!(%error, "could not read the guest's bridge address");
            }
            Ok::<_, EngineError>(())
        }
        .await;
        let outcome = match result {
            Ok(()) => InternalEvent::AgentReady,
            Err(error) => InternalEvent::BootFailed(error.to_string()),
        };
        let _ = events.send(Completion { epoch, outcome });
        drop(reservation);
    }

    async fn wait_for_storage_agent(
        &self,
        timeout: Duration,
        cancelled: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if cancelled.is_cancelled() {
                return Err(EngineError::Vm("storage recovery boot cancelled".into()));
            }
            self.machine_manager.check_agent_connections_open()?;
            let manager = Arc::clone(&self.machine_manager);
            let name = self.machine_name.clone();
            let probe = tokio::task::spawn_blocking(move || manager.connect_agent(&name))
                .await
                .map_err(|error| EngineError::Vm(format!("storage agent connection: {error}")))?;
            let result = match probe {
                Ok(agent) => {
                    agent
                        .watch_readiness_with_cancel(
                            false,
                            deadline.saturating_duration_since(tokio::time::Instant::now()),
                            "storage-recovery-boot",
                            cancelled,
                        )
                        .await
                }
                Err(error) => Err(error),
            };
            match result {
                Ok(_) => {
                    self.health_monitor.record_success();
                    return Ok(());
                }
                Err(error)
                    if cancelled.is_cancelled() || tokio::time::Instant::now() >= deadline =>
                {
                    return Err(error);
                }
                Err(error) => tracing::debug!(%error, "storage recovery agent is not ready"),
            }
            tokio::select! {
                () = cancelled.cancelled() => {},
                () = tokio::time::sleep(Duration::from_millis(25)) => {},
            }
        }
    }

    /// Boots the VM end-to-end (create if needed, start with retries, wait for
    /// the agent) and reports the outcome to the actor, tagged with the epoch
    /// this sub-task was spawned under.
    pub(super) async fn run_boot(
        self: Arc<Self>,
        create: bool,
        timeout: Duration,
        epoch: u64,
        events: &mpsc::UnboundedSender<Completion>,
    ) {
        let outcome = match self.boot(create, timeout).await {
            Ok(()) => InternalEvent::AgentReady,
            Err(e) => InternalEvent::BootFailed(e.to_string()),
        };
        let _ = events.send(Completion { epoch, outcome });
    }

    /// Gracefully stops the VM (force-stop fallback) and reports the outcome,
    /// tagged with the epoch this sub-task was spawned under.
    pub(super) async fn run_stop(
        self: Arc<Self>,
        epoch: u64,
        events: &mpsc::UnboundedSender<Completion>,
    ) {
        // Stop health monitoring before tearing the VM down.
        self.health_monitor.stop();

        let mm = Arc::clone(&self.machine_manager);
        let name = self.machine_name.clone();
        // Shutdown waits for host release and guest teardown; keep the wait off async workers.
        let stop_result = tokio::task::spawn_blocking(move || {
            mm.stop(
                &name,
                Some(Duration::from_secs(
                    arcbox_constants::timeouts::HOST_SHUTDOWN_TIMEOUT_SECS,
                )),
            )
        })
        .await
        .map_err(|e| EngineError::Vm(format!("stop task panicked: {e}")))
        .and_then(|r| r);

        let outcome = match stop_result {
            Ok(()) => {
                tracing::info!("Default VM stopped");
                InternalEvent::Stopped
            }
            Err(e) => InternalEvent::StopFailed(e.to_string()),
        };
        let _ = events.send(Completion { epoch, outcome });
    }

    /// Reboots the VM in place (guest PSCI SYSTEM_RESET), then waits for the
    /// agent, reporting the outcome tagged with this sub-task's epoch. Mirrors
    /// [`run_boot`](Self::run_boot) so the actor treats a reboot exactly like a
    /// boot (AgentReady promotes back to running; BootFailed lands in failed).
    pub(super) async fn run_reboot(
        self: Arc<Self>,
        timeout: Duration,
        epoch: u64,
        events: &mpsc::UnboundedSender<Completion>,
    ) {
        let outcome = match self.reboot(timeout).await {
            Ok(()) => InternalEvent::AgentReady,
            Err(e) => InternalEvent::BootFailed(e.to_string()),
        };
        let _ = events.send(Completion { epoch, outcome });
    }

    /// Reboot body: a full teardown + fresh boot of the VMM (blocking), then
    /// agent readiness + clock sync — the tail of `boot` without the
    /// create/drift step, since the machine record and disks are unchanged.
    async fn reboot(&self, timeout: Duration) -> Result<()> {
        self.machine_manager.check_agent_connections_open()?;
        self.prepare_storage()?;
        let mm = Arc::clone(&self.machine_manager);
        let name = self.machine_name.clone();
        // `reboot` is a synchronous stop + re-init + start; keep it off the
        // async workers.
        tokio::task::spawn_blocking(move || mm.reboot(&name))
            .await
            .map_err(|e| EngineError::Vm(format!("reboot task panicked: {e}")))??;
        // The teardown dropped the bridge along with the VMM; the fresh boot
        // created a new one, so the host container-subnet route must be
        // reinstalled exactly like after a normal start.
        self.spawn_route_reconciler();
        self.wait_for_agent(timeout).await?;
        self.sync_guest_clock().await;
        self.record_bridge_address().await;
        Ok(())
    }

    /// The boot body: drift check, optional (re)create, start loop with
    /// recovery retries, then agent readiness.
    async fn boot(&self, create_hint: bool, timeout: Duration) -> Result<()> {
        self.machine_manager.check_agent_connections_open()?;
        self.prepare_storage()?;
        let existing_machine = self.machine_manager.get(&self.machine_name);
        let machine_exists = existing_machine.is_some();
        if !create_hint && !machine_exists {
            tracing::warn!(
                "default machine missing while lifecycle state indicates existing VM; recreating"
            );
        }

        // Recreate the persisted machine if any daemon-overridable field has
        // drifted from the desired config. The desired kernel + cmdline are
        // resolved through the same `resolve_desired_boot` path that
        // `create_default_machine` uses, so drift detection can never disagree
        // with what would actually be created. Resolving assets may download,
        // which is why the whole check lives in this sub-task rather than the
        // actor.
        let desired_boot = match self.resolve_desired_boot().await {
            Ok(boot) => Some(boot),
            Err(e) => {
                tracing::warn!(error = %e, "could not resolve desired boot params; skipping boot-dependent drift fields");
                None
            }
        };
        let desired_vm = self.desired_vm();
        let drift_reason = existing_machine
            .as_ref()
            .and_then(|machine| machine_drift_reason(machine, &desired_vm, desired_boot.as_ref()));
        if let Some(field) = drift_reason {
            let m = existing_machine.as_ref().unwrap();
            tracing::warn!(
                drifted_field = field,
                persisted_cpus = m.cpus,
                persisted_memory = m.memory_mb,
                persisted_kernel = m.kernel.as_deref().unwrap_or("none"),
                desired_cpus = desired_vm.cpus,
                desired_memory = desired_vm.memory_mb,
                "default machine config drifted from desired defaults; recreating"
            );
            let _ = self.machine_manager.remove(&self.machine_name, true);
        }

        if create_hint || !machine_exists || drift_reason.is_some() {
            self.create_default_machine().await?;
            self.event_bus.publish(Event::MachineCreated {
                name: self.machine_name.clone(),
            });
        }

        // Time the fresh boot (VM start -> agent ready) so the boot latency is
        // one greppable structured event against the <1.5s cold / <500ms warm
        // targets. `boot` only runs on a fresh start, so no boot is ever
        // double-counted.
        let boot_start = std::time::Instant::now();
        self.start_with_retries(timeout).await?;
        self.wait_for_agent(timeout).await?;
        tracing::info!(
            boot_ms = boot_start.elapsed().as_millis() as u64,
            "guest boot ready"
        );
        self.sync_guest_clock().await;
        self.record_bridge_address().await;

        // Reset recovery counters on a fully successful boot.
        self.recovery.reset();
        self.health_monitor.reset();

        Ok(())
    }

    /// Pushes the host wall clock into the guest right after readiness.
    ///
    /// The ping request carries `timestamp_secs`, which the agent applies
    /// via `clock_settime`. VZ guests read wall time from the platform
    /// RTC, but the HV backend exposes no RTC device — without this push
    /// the guest clock stays at the kernel default epoch and every TLS
    /// handshake fails certificate validity checks. Best effort: a failed
    /// sync only warns (readiness already proved the agent reachable, and
    /// the guest can also be synced by any later ping — the daemon's wake
    /// observer re-syncs after every host sleep, ABX-518).
    async fn sync_guest_clock(&self) {
        let result = Arc::clone(&self.machine_manager)
            .ping_agent(self.machine_name.clone())
            .await;
        match result {
            Ok(()) => tracing::info!("guest wall clock synced from host"),
            Err(e) => tracing::warn!(error = %e, "guest clock sync ping failed"),
        }
    }

    /// Records the guest's bridge NIC address on the machine record, which
    /// is what publishes the System VM as `default.machine.arcbox.local`. Runs
    /// before the actor hears `AgentReady`, so the `MachineStarted` it then
    /// publishes finds the address already on the record. Best effort: a
    /// VM without a bridge NIC simply has no name on the Mac.
    async fn record_bridge_address(&self) {
        let result = Arc::clone(&self.machine_manager)
            .record_bridge_address(self.machine_name.clone())
            .await;
        match result {
            Ok(Some(ip)) => tracing::info!(bridge_ip = %ip, "guest bridge address recorded"),
            Ok(None) => tracing::info!("guest reports no bridge address"),
            Err(e) => tracing::warn!(error = %e, "could not read the guest's bridge address"),
        }
    }

    /// Starts the machine, retrying per the recovery policy within `timeout`,
    /// recreating the machine if it disappeared underneath us.
    async fn start_with_retries(&self, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            self.machine_manager.check_agent_connections_open()?;
            // The record keeps the configured backend; this start boots the
            // one the host can run.
            let started = match self
                .machine_manager
                .set_boot_backend(&self.machine_name, self.effective_backend())
            {
                Ok(()) => self.machine_manager.start(&self.machine_name).await,
                Err(e) => Err(e),
            };
            match started {
                Ok(()) => {
                    tracing::info!("Default VM started successfully");
                    self.spawn_route_reconciler();
                    return Ok(());
                }
                Err(e) if e.is_platform_unsupported() => {
                    // A property of the host: a retry seconds later meets the
                    // same host and would only delay the failure the caller
                    // has to report.
                    tracing::warn!(error = %e, "VM cannot start on this host; not retrying");
                    return Err(e);
                }
                Err(e) => {
                    self.machine_manager.check_agent_connections_open()?;
                    if is_not_found_error(&e) {
                        tracing::warn!(
                            "default machine disappeared before start; recreating and retrying"
                        );
                        self.create_default_machine().await?;
                        self.event_bus.publish(Event::MachineCreated {
                            name: self.machine_name.clone(),
                        });
                        continue;
                    }

                    tracing::warn!("Failed to start VM: {}", e);

                    // Check if we should retry.
                    // Avoid wrapping "VM error: ..." multiple times when propagating.
                    let recovery_error = match &e {
                        EngineError::Vm(msg) => msg.as_str(),
                        _ => &e.to_string(),
                    };
                    match self.recovery.handle_failure(recovery_error) {
                        RecoveryAction::RetryAfter(delay) => {
                            if tokio::time::Instant::now() + delay > deadline {
                                return Err(EngineError::Vm(format!(
                                    "VM startup timeout after {} retries",
                                    self.recovery.retry_count()
                                )));
                            }

                            tracing::info!("Retrying VM start in {:?}", delay);
                            tokio::time::sleep(delay).await;
                        }
                        RecoveryAction::GiveUp(err) => {
                            return Err(EngineError::Vm(err));
                        }
                    }
                }
            }
        }
    }

    /// Fires the composer-installed route hook.
    ///
    /// Host-side route installation (bridge discovery + privileged-helper
    /// retries) lives above the engine; the composing layer injects it via
    /// `VmLifecycleConfig::route_hook` (see arcbox-core's
    /// `route_reconciler::system_vm_route_hook`). `None` means no host
    /// routing applies (non-macOS, or tests).
    fn spawn_route_reconciler(&self) {
        if let Some(hook) = &self.config.route_hook {
            hook.call();
        }
    }

    fn prepare_storage(&self) -> Result<()> {
        crate::machine::shares::reconcile_system_storage_manifests_to_host(&self.data_dir)?;
        let directory = self.data_dir.join(arcbox_constants::paths::host::DATA);
        if let Err(error) = arcbox_storage::prepare_pair(
            &directory.join(&self.data_image_filename),
            &directory.join(metadata_image_filename(&self.data_image_filename)),
            DOCKER_DATA_IMAGE_SIZE_BYTES,
            DOCKER_METADATA_IMAGE_SIZE_BYTES,
        ) {
            // The hold survives lifecycle error conversion and blocks later boot attempts.
            std::fs::create_dir_all(self.data_dir.join("storage-recovery"))?;
            std::fs::File::open(&self.data_dir)?.sync_all()?;
            arcbox_atomic_file::write(
                &self.machine_manager.storage_hold_path(),
                uuid::Uuid::new_v4().to_string().as_bytes(),
            )
            .map_err(|persist| {
                EngineError::config(format!(
                    "{error}; could not persist storage protection: {persist}"
                ))
            })?;
            return Err(EngineError::config(error.to_string()));
        }
        crate::machine::prepare_guest_shares(
            &self.data_dir,
            crate::machine::GuestShareRole::SystemVm,
        )?;
        Ok(())
    }
    /// Creates the default machine with EROFS rootfs and no initramfs.
    ///
    /// Block devices:
    /// - vda: rootfs.erofs (read-only)
    /// - vdb: docker-data.img (read-write, btrfs bulk data)
    /// - vdc: docker-meta.img (read-write, ext4 metadata volume)
    async fn create_default_machine(&self) -> Result<()> {
        let boot = self.resolve_desired_boot().await?;
        self.machine_manager
            .create(self.default_machine_config(boot))
            .await?;
        Ok(())
    }

    pub(super) fn default_machine_config(&self, boot: DesiredBoot) -> MachineConfig {
        let rootfs_path = boot.rootfs_image.to_string_lossy().to_string();

        // Block devices: vda = EROFS rootfs (read-only), vdb = Docker data (read-write).
        let mut block_devices = vec![crate::vm::BlockDeviceConfig {
            path: rootfs_path.clone(),
            read_only: true,
        }];

        // Attach persistent Docker data disk.
        let docker_data_image = self
            .data_dir
            .join(arcbox_constants::paths::host::DATA)
            .join(&self.data_image_filename);

        // Don't inject docker_data_device into cmdline — let the agent
        // auto-detect. It prefers /dev/arcboxhvc1 (HVC fast path) when
        // available, falling back to /dev/vdb (VirtIO block).
        block_devices.push(crate::vm::BlockDeviceConfig {
            path: docker_data_image.to_string_lossy().to_string(),
            read_only: false,
        });

        // Attach the ext4 metadata volume (vdc): the fsync-hot boltdb
        // metadata lives there while bulk data stays on the btrfs data disk.
        // The two images are a paired set — see
        // ../company/engineering/arcbox/plans/ext4-metadata-volume.md.
        let metadata_image = self
            .data_dir
            .join(arcbox_constants::paths::host::DATA)
            .join(metadata_image_filename(&self.data_image_filename));
        block_devices.push(crate::vm::BlockDeviceConfig {
            path: metadata_image.to_string_lossy().to_string(),
            read_only: false,
        });

        let desired_vm = self.desired_vm();
        let config = MachineConfig {
            name: self.machine_name.clone(),
            cpus: desired_vm.cpus,
            memory_mb: desired_vm.memory_mb,
            disk_gb: desired_vm.disk_gb,
            kernel: Some(boot.kernel),
            cmdline: Some(boot.cmdline),
            block_devices,
            rootfs: None,
            mounts: Vec::new(),
            web_ports: Default::default(),
            distro: None,
            distro_version: None,
            backend: self.backend(),
            // Host Rosetta capability. Whether the Rosetta share is actually
            // wired is decided per-backend at VM build time (VZ only), so the
            // value stays correct across a backend switch — see
            // `VmManager::build_vmm_config`.
            enable_rosetta: desired_vm.rosetta,
            // The System VM hosts sandboxes, so it is the one machine that
            // may run a hypervisor. The VZ build honours it only when the
            // host supports nested virtualization.
            nested_virt: true,
        };

        tracing::info!(
            "Creating default machine: cpus={}, memory={}MB, kernel={}, rootfs={}",
            config.cpus,
            config.memory_mb,
            config.kernel.as_deref().unwrap_or("default"),
            rootfs_path,
        );

        config
    }

    /// Resolves the default VM's boot parameters (kernel image, final kernel
    /// command line, and rootfs image) from config + boot assets.
    ///
    /// Shared by [`Self::create_default_machine`] and the drift check in
    /// [`Self::boot`] so machine creation and drift detection always agree on
    /// the desired kernel and cmdline. The cmdline is the base (explicit
    /// override or the boot manifest default) with `quiet` stripped,
    /// `earlycon` ensured, the guest docker vsock port injected, and the
    /// HV debug-console token attached.
    async fn resolve_desired_boot(&self) -> Result<DesiredBoot> {
        let assets = self.boot_assets.get_assets().await?;
        Ok(self.desired_boot(assets))
    }

    pub(super) fn desired_boot(
        &self,
        assets: arcbox_image::boot_assets::BootAssets,
    ) -> DesiredBoot {
        let mut cmdline = self
            .config
            .default_vm
            .cmdline
            .clone()
            .unwrap_or(assets.cmdline);

        // Strip "quiet" so kernel boot messages are visible on the serial console.
        cmdline = cmdline
            .split_whitespace()
            .filter(|t| *t != "quiet")
            .collect::<Vec<_>>()
            .join(" ");

        // Ensure an explicit earlycon directive so early boot output reaches the
        // host `guest_serial` log — but only on the custom-HV backend, whose PL011
        // emulator the directive targets (VZ has no such device). See
        // `ensure_earlycon`. The cmdline follows the backend that boots, so a
        // QEMU fallback reads the same cmdline as the VZ record it boots.
        cmdline = ensure_earlycon(cmdline, self.effective_backend());

        // Inject guest docker vsock port if configured.
        if let Some(port) = self.config.guest_docker_vsock_port {
            if !cmdline
                .split_whitespace()
                .any(|token| token.starts_with(GUEST_DOCKER_VSOCK_PORT_KEY))
            {
                cmdline.push(' ');
                cmdline.push_str(GUEST_DOCKER_VSOCK_PORT_KEY);
                cmdline.push_str(&port.to_string());
            }
        }

        cmdline = with_network_config(
            cmdline,
            self.config.container_network,
            &self.config.dns_domain,
        );

        let guest_manifest = arcbox_storage::manifest_path(
            &std::path::Path::new("/arcbox/storage").join(&self.data_image_filename),
        );
        cmdline = cmdline
            .split_whitespace()
            .filter(|token| !token.starts_with(arcbox_storage::MANIFEST_CMDLINE_KEY))
            .collect::<Vec<_>>()
            .join(" ");
        cmdline.push(' ');
        cmdline.push_str(arcbox_storage::MANIFEST_CMDLINE_KEY);
        cmdline.push_str(&guest_manifest.to_string_lossy());

        // Declare the ext4 metadata device this machine attaches as vdc.
        // Unlike the data device (auto-detected for its HVC fast path), the
        // declaration is authoritative: key present → the agent waits for
        // the node and hard-fails if it never appears; key absent (older
        // daemon) → the agent skips the metadata volume without probing.
        if !cmdline
            .split_whitespace()
            .any(|token| token.starts_with(DOCKER_METADATA_DEVICE_KEY))
        {
            cmdline.push(' ');
            cmdline.push_str(DOCKER_METADATA_DEVICE_KEY);
            cmdline.push_str(DOCKER_METADATA_BLOCK_DEVICE);
        }

        // The pinned boot version names both the manifest and the immutable
        // Btrfs runtime generation the guest materializes from it.
        cmdline = cmdline
            .split_whitespace()
            .filter(|token| !token.starts_with(RUNTIME_GENERATION_KEY))
            .collect::<Vec<_>>()
            .join(" ");
        cmdline.push(' ');
        cmdline.push_str(RUNTIME_GENERATION_KEY);
        cmdline.push_str(&assets.version);

        // Always attach an interactive debug console on the custom-HV backend.
        // An operator can `socat - UNIX-CONNECT:<sock>` to get a serial root
        // shell into the guest even when early boot hangs before networking
        // (the dominant HV cold-boot failure mode). This token is the single
        // source of truth: the host opens the socket at `<sock>` and the guest
        // rcS keys off the same token to spawn the shell. HV-only — the token
        // targets the HV virtio-console wiring; VZ owns its console internally.
        // The socket lives under the per-user data dir (same-user access only).
        // Escape hatch to A/B-test the console's effect on the flaky HV cold
        // boot: `ARCBOX_NO_DEBUG_CONSOLE=1` strips any token (host attaches no
        // console, guest rcS spawns no shell). Default: console always attached.
        let backend_has_debug_console = match self.effective_backend() {
            arcbox_vmm::VmBackend::Hv => true,
            arcbox_vmm::VmBackend::Vz | arcbox_vmm::VmBackend::Qemu => false,
        };
        if std::env::var_os("ARCBOX_NO_DEBUG_CONSOLE").is_some() {
            cmdline = cmdline
                .split_whitespace()
                .filter(|t| !t.starts_with(DEBUG_CONSOLE_KEY))
                .collect::<Vec<_>>()
                .join(" ");
        } else if backend_has_debug_console
            && !cmdline
                .split_whitespace()
                .any(|t| t.starts_with(DEBUG_CONSOLE_KEY))
        {
            let sock = self.data_dir.join("run").join("console.sock");
            if let Some(parent) = sock.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            cmdline.push(' ');
            cmdline.push_str(DEBUG_CONSOLE_KEY);
            cmdline.push_str(&sock.to_string_lossy());
        }

        DesiredBoot {
            kernel: assets.kernel.to_string_lossy().to_string(),
            cmdline,
            rootfs_image: assets.rootfs_image,
        }
    }

    /// Waits for the agent to become ready.
    ///
    /// On QEMU the wait also fails as soon as the VM stops on its own: the
    /// guest powered off or reset, or QEMU exited. Its process is the whole
    /// VM, so no agent can answer once it is gone, and waiting out `timeout`
    /// (which a shutdown joins) would only delay the failure. VZ and HV
    /// wait as before.
    async fn wait_for_agent(&self, timeout: Duration) -> Result<()> {
        if self.effective_backend() != arcbox_vmm::VmBackend::Qemu {
            return self.probe_agent(timeout, false).await;
        }
        tokio::select! {
            result = self.probe_agent(timeout, true) => result,
            reset = self.stopped_on_its_own() => Err(stopped_before_agent_error(reset)),
        }
    }

    /// Resolves once the VM stopped on its own, with whether the guest asked
    /// for a reset ([`crate::machine::MachineManager::vm_self_stopped`]).
    async fn stopped_on_its_own(&self) -> bool {
        loop {
            if let Some(reset) = self.machine_manager.vm_self_stopped(&self.machine_name) {
                return reset;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The agent wait itself. With `ends_with_vm` the blocking probe also
    /// returns once the VM stopped on its own, so the thread does not outlive
    /// a [`Self::wait_for_agent`] that already failed.
    pub(super) async fn probe_agent(&self, timeout: Duration, ends_with_vm: bool) -> Result<()> {
        // Per-boot correlation id: stamped on every readiness RPC so the host's
        // wait logs and the guest's RPC-dispatch logs can be matched for one boot.
        let boot_id = uuid::Uuid::new_v4().to_string();
        tracing::debug!(boot_id = %boot_id, "Waiting for agent to become ready...");

        enum AgentProbe {
            Ready,
            Watch(crate::agent_client::AgentClient),
        }

        let mm = Arc::clone(&self.machine_manager);
        let machine_name = self.machine_name.clone();
        let boot_id_blocking = boot_id.clone();

        // Run the entire probe loop on a blocking thread. On macOS HV backend,
        // the agent transport is AF_UNIX socketpair → BlockingVsockTransport.
        // Rapid connect/teardown of these fds stalls the tokio kqueue reactor's
        // timer wheel, so neither tokio::time::sleep nor tokio::time::timeout
        // can be used reliably inside this loop. spawn_blocking isolates the
        // probe from the async runtime entirely.
        let probe_result = tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + timeout;
            // Failed probes are ~1ms (vsock RST via the event-driven RX
            // path), so a tight interval costs little and bounds the
            // discovery overshoot once the agent starts listening.
            let poll_interval = Duration::from_millis(25);
            // Remember the last genuine readiness error so an exhausted deadline
            // surfaces it instead of a bare "timeout" (a guest-reported failure
            // also arrives here as an Err).
            let mut last_readiness_err: Option<String> = None;

            while std::time::Instant::now() < deadline {
                mm.check_agent_connections_open()?;
                if ends_with_vm && let Some(reset) = mm.vm_self_stopped(&machine_name) {
                    return Err(stopped_before_agent_error(reset));
                }
                // connect_agent discovers when the guest starts listening on
                // the agent vsock port, then the readiness event stream waits
                // for the guest to report a terminal state.
                //
                // On the HV AF_UNIX socketpair, connect_agent can succeed
                // optimistically *before* the guest agent is actually listening
                // (the guest's /sbin/init has not even run yet at this point),
                // so the readiness read then fails with EOF. That is a normal
                // "not ready yet" race, not a fatal protocol error — keep
                // polling until a genuine readiness event arrives or the
                // deadline elapses. HV's AF_UNIX transport stays on this
                // blocking thread; async transports are handed back to tokio.
                match mm.connect_agent(&machine_name) {
                    Ok(mut agent) if agent.is_blocking() => {
                        // Protocol handshake before the readiness watch: Ping
                        // is understood by every agent generation, so a stale
                        // staged agent fails the boot here with an actionable
                        // protocol error instead of an opaque readiness
                        // timeout (the ABX-385 failure mode). A ping transport
                        // error is the usual "not listening yet" race — retry.
                        match agent.ping_blocking() {
                            Ok(resp) => {
                                crate::agent_client::AgentClient::check_agent_protocol(&resp)?;
                            }
                            Err(e) => {
                                mm.check_agent_connections_open()?;
                                tracing::debug!("agent not answering ping yet: {e}");
                                last_readiness_err = Some(e.to_string());
                                std::thread::sleep(poll_interval);
                                continue;
                            }
                        }
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            return Err(agent_timeout_error(last_readiness_err.as_deref()));
                        }
                        match agent.watch_readiness_blocking(false, remaining, &boot_id_blocking) {
                            Ok(_) => return Ok(AgentProbe::Ready),
                            Err(e) => {
                                mm.check_agent_connections_open()?;
                                tracing::debug!("agent not ready yet: {e}");
                                last_readiness_err = Some(e.to_string());
                            }
                        }
                    }
                    Ok(agent) => return Ok(AgentProbe::Watch(agent)),
                    Err(e) => {
                        mm.check_agent_connections_open()?;
                        tracing::debug!("Agent connection failed: {e}");
                    }
                }

                std::thread::sleep(poll_interval);
            }

            Err(agent_timeout_error(last_readiness_err.as_deref()))
        })
        .await
        .map_err(|e| EngineError::Vm(format!("probe task panicked: {e}")))?;

        match probe_result? {
            AgentProbe::Ready => {}
            AgentProbe::Watch(first_agent) => {
                // Mirror the blocking path's tolerance: an async transport may
                // also connect before the guest agent is listening, so retry
                // both the connect and the readiness watch (reconnecting each
                // round) until it yields a genuine event or the timeout elapses.
                let deadline = tokio::time::Instant::now() + timeout;
                let mut next_agent = Some(first_agent);
                let mut last_readiness_err: Option<String> = None;
                loop {
                    self.machine_manager.check_agent_connections_open()?;
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(agent_timeout_error(last_readiness_err.as_deref()));
                    }
                    // Reuse the connection from the probe loop on the first
                    // iteration, then reconnect on each retry.
                    let mut agent = match next_agent.take() {
                        Some(agent) => agent,
                        None => match self.machine_manager.connect_agent(&self.machine_name) {
                            Ok(agent) => agent,
                            Err(e) => {
                                self.machine_manager.check_agent_connections_open()?;
                                tracing::debug!("agent reconnect failed: {e}");
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                continue;
                            }
                        },
                    };
                    // Protocol handshake before the readiness watch — mirrors
                    // the blocking arm: a stale agent fails loudly here, a
                    // ping transport error is a "not listening yet" retry.
                    // The async unary ping has no native deadline (the
                    // blocking transport does), so bound it by the remaining
                    // boot budget or a silent agent could hang the handshake
                    // past the startup timeout.
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(agent_timeout_error(last_readiness_err.as_deref()));
                    }
                    match tokio::time::timeout(remaining, agent.ping()).await {
                        Ok(Ok(resp)) => {
                            crate::agent_client::AgentClient::check_agent_protocol(&resp)?;
                        }
                        Ok(Err(e)) => {
                            self.machine_manager.check_agent_connections_open()?;
                            tracing::debug!("agent not answering ping yet: {e}");
                            last_readiness_err = Some(e.to_string());
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            continue;
                        }
                        Err(_) => {
                            return Err(agent_timeout_error(Some(
                                "handshake ping timed out before the agent answered",
                            )));
                        }
                    }
                    // Recompute the budget after a potentially slow reconnect so
                    // watch_readiness doesn't block past the deadline.
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(agent_timeout_error(last_readiness_err.as_deref()));
                    }
                    match agent.watch_readiness(false, remaining, &boot_id).await {
                        Ok(_) => break,
                        Err(e) => {
                            self.machine_manager.check_agent_connections_open()?;
                            tracing::debug!("agent not ready yet: {e}");
                            last_readiness_err = Some(e.to_string());
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                }
            }
        }

        // Back on async context — do async follow-up work.
        tracing::info!(boot_id = %boot_id, "Agent is ready");
        self.health_monitor.record_success();

        Ok(())
    }
}

/// Replaces network tokens with the validated lifecycle values.
pub(super) fn with_network_config(
    cmdline: String,
    network: ContainerNetwork,
    domain: &Domain,
) -> String {
    let mut cmdline = cmdline
        .split_whitespace()
        .filter(|token| {
            !token.starts_with(CONTAINER_NETWORK_KEY) && !token.starts_with(DNS_DOMAIN_KEY)
        })
        .collect::<Vec<_>>()
        .join(" ");
    if !cmdline.is_empty() {
        cmdline.push(' ');
    }
    cmdline.push_str(CONTAINER_NETWORK_KEY);
    cmdline.push_str(&network.to_string());
    cmdline.push(' ');
    cmdline.push_str(DNS_DOMAIN_KEY);
    cmdline.push_str(domain.as_str());
    cmdline
}

/// Ensures an explicit `earlycon=` directive on the custom-HV backend.
///
/// A bare `earlycon` relies on the device-tree `stdout-path` and produces nothing
/// on the custom-HV PL011 emulator, so on `Hv` it is upgraded to the pinned
/// `earlycon=pl011,<base>` form. The `Vz` backend has no PL011 MMIO device (it
/// uses a VirtIO console), so pointing the kernel at that address would break VZ
/// early boot — its cmdline is left untouched. An explicit operator `earlycon=`
/// is always respected.
pub(super) fn ensure_earlycon(cmdline: String, backend: arcbox_vmm::VmBackend) -> String {
    match backend {
        arcbox_vmm::VmBackend::Hv => {}
        // QEMU's virt PL011 sits elsewhere and has no chardev; the guest's
        // console is `hvc0`, as on VZ.
        arcbox_vmm::VmBackend::Vz | arcbox_vmm::VmBackend::Qemu => return cmdline,
    }
    if cmdline
        .split_whitespace()
        .any(|t| t.starts_with("earlycon="))
    {
        return cmdline;
    }
    let mut tokens: Vec<&str> = cmdline
        .split_whitespace()
        .filter(|t| *t != "earlycon")
        .collect();
    tokens.push(HV_EARLYCON_DIRECTIVE);
    tokens.join(" ")
}

/// Builds the "timeout waiting for agent" error, folding in the last observed
/// readiness error so a genuine guest-reported failure isn't masked as a plain
/// timeout (per-iteration errors are otherwise only logged at debug level).
pub(super) fn agent_timeout_error(last_error: Option<&str>) -> EngineError {
    match last_error {
        Some(e) => EngineError::Vm(format!("timeout waiting for agent (last error: {e})")),
        None => EngineError::Vm("timeout waiting for agent".to_string()),
    }
}

/// The boot failure of a VM that stopped before its agent answered.
fn stopped_before_agent_error(reset: bool) -> EngineError {
    let how = if reset { "reset" } else { "stopped" };
    EngineError::Vm(format!(
        "VM {how} before its agent became ready; see the guest serial log"
    ))
}

const fn is_not_found_error(err: &EngineError) -> bool {
    matches!(err, EngineError::Common(CommonError::NotFound(_)))
}

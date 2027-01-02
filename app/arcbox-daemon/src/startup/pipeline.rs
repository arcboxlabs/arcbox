//! Typed daemon startup pipeline.
//!
//! Each step consumes the previous state and returns the next one, so `main.rs`
//! can show the startup order directly while Rust types enforce it.

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use arcbox_api::SetupPhase;
use arcbox_core::Runtime;
use tracing::{info, warn};

use crate::context::{ControlPlane, DaemonContext, EarlyContext, ServiceHandles, StartupHandles};
use crate::{DaemonArgs, recovery, services};

use super::{
    acquire_lock, assets, host_mounts, init_early, init_runtime, prepare_assets, wait_for_resources,
};

/// Entry point for the daemon startup lifecycle.
pub struct Startup {
    args: DaemonArgs,
    handles: StartupHandles,
}

pub struct ReadyDaemon {
    pub ctx: Arc<DaemonContext>,
    pub handles: ServiceHandles,
}

impl Startup {
    /// Creates a startup pipeline from parsed daemon arguments.
    ///
    /// `handles` is created by the caller before the pipeline runs so a
    /// shutdown signal arriving mid-startup can reach the pipeline's
    /// published state (setup stream, cancellation token, runtime).
    pub fn from_args(args: DaemonArgs, handles: StartupHandles) -> Self {
        Self { args, handles }
    }

    /// Prepares host directories and pre-lock context.
    pub async fn prepare_host(self) -> Result<HostPrepared> {
        info!("Starting ArcBox daemon...");
        let early =
            record_startup_phase("prepare_host", init_early(self.args, self.handles)).await?;
        Ok(HostPrepared { early })
    }
}

pub struct HostPrepared {
    early: EarlyContext,
}

impl HostPrepared {
    /// Acquires the exclusive daemon lease.
    pub async fn acquire_daemon_lease(self) -> Result<DaemonLeased> {
        let ctx = record_startup_phase("acquire_daemon_lease", acquire_lock(self.early)).await?;
        Ok(DaemonLeased { ctx: Arc::new(ctx) })
    }
}

pub struct DaemonLeased {
    ctx: Arc<DaemonContext>,
}

impl DaemonLeased {
    /// Starts gRPC and binds the DNS socket before the slow runtime phases,
    /// so clients can observe progress and a taken DNS port fails startup
    /// before any VM boots.
    pub async fn start_control_plane(self) -> Result<ControlPlaneStarted> {
        let control_plane = record_startup_phase(
            "start_control_plane",
            services::start_control_plane(&self.ctx),
        )
        .await?;
        Ok(ControlPlaneStarted {
            ctx: self.ctx,
            control_plane,
        })
    }
}

pub struct ControlPlaneStarted {
    ctx: Arc<DaemonContext>,
    control_plane: ControlPlane,
}

impl ControlPlaneStarted {
    /// Waits for stale resource holders from a previous daemon to release,
    /// and releases what one left under the host mount root.
    pub async fn release_stale_resources(self) -> Result<ResourcesReleased> {
        record_startup_phase("release_stale_resources", async {
            wait_for_resources(&self.ctx).await?;
            host_mounts::prepare(&self.ctx).await
        })
        .await?;
        Ok(ResourcesReleased {
            ctx: self.ctx,
            control_plane: self.control_plane,
        })
    }
}

pub struct ResourcesReleased {
    ctx: Arc<DaemonContext>,
    control_plane: ControlPlane,
}

impl ResourcesReleased {
    /// Reconciles bundle, downloaded, and staged assets for this app version.
    pub async fn prepare_assets(self) -> Result<AssetsPrepared> {
        let assets = record_startup_phase("prepare_assets", prepare_assets(&self.ctx)).await?;
        info!(agent = ?assets.agent(), "Startup assets prepared");
        Ok(AssetsPrepared {
            ctx: self.ctx,
            control_plane: self.control_plane,
            assets,
        })
    }
}

pub struct AssetsPrepared {
    ctx: Arc<DaemonContext>,
    control_plane: ControlPlane,
    assets: assets::PreparedAssets,
}

impl AssetsPrepared {
    /// Constructs Runtime and prepares the shared Machine host.
    pub async fn boot_runtime(self) -> Result<RuntimeBooted> {
        let runtime = record_startup_phase("boot_runtime", init_runtime(&self.ctx)).await?;
        Ok(RuntimeBooted {
            ctx: self.ctx,
            control_plane: self.control_plane,
            runtime,
            assets: self.assets,
        })
    }
}

pub struct RuntimeBooted {
    ctx: Arc<DaemonContext>,
    control_plane: ControlPlane,
    runtime: Arc<Runtime>,
    assets: assets::PreparedAssets,
}

impl RuntimeBooted {
    /// Starts services that require an initialized runtime.
    pub async fn start_runtime_services(self) -> Result<RuntimeServicesStarted> {
        let handles = record_startup_phase("start_runtime_services", async {
            let handles =
                services::start_host_services(&self.ctx, &self.runtime, self.control_plane).await?;
            recovery::prepare_host(&self.ctx, &self.runtime, handles.dns_port).await?;
            #[cfg(target_os = "macos")]
            if self.runtime.config().tls.enabled {
                crate::tls_signer::spawn(&self.ctx, &self.runtime).await;
            }
            Ok(handles)
        })
        .await?;
        // Host listeners and the explicitly requested resolver are available before admission.
        self.ctx
            .setup_state
            .set_phase(SetupPhase::NetworkReady, "Network services ready");
        Ok(RuntimeServicesStarted {
            ctx: self.ctx,
            handles,
            runtime: self.runtime,
            assets: self.assets,
        })
    }
}

pub struct RuntimeServicesStarted {
    ctx: Arc<DaemonContext>,
    handles: ServiceHandles,
    runtime: Arc<Runtime>,
    assets: assets::PreparedAssets,
}

impl RuntimeServicesStarted {
    /// Marks startup complete and returns handles for the shutdown loop.
    pub async fn mark_ready(self) -> Result<ReadyDaemon> {
        record_startup_phase("mark_ready", async {
            crate::disk_reclaim::spawn(&self.ctx, &self.runtime);
            crate::memory_reclaim::spawn(&self.ctx, &self.runtime);
            crate::nfs_mount::spawn(&self.ctx, &self.runtime);
            crate::ssh_agent::spawn(&self.ctx, &self.runtime);
            crate::machine_dns::spawn(&self.ctx, &self.runtime);
            crate::machine_mount::spawn(&self.ctx, &self.runtime);
            self.admit_host_and_start_system().await?;

            println!("ArcBox daemon started");
            println!("  gRPC API:   {}", self.ctx.layout.grpc_socket.display());
            println!("  DNS:        127.0.0.1:{}", self.handles.dns_port);
            println!("  Data:       {}", self.ctx.layout.data_dir.display());
            println!();
            if self.runtime.config().vm.autostart {
                println!(
                    "System VM starts independently; watch setup status for Docker readiness."
                );
            } else {
                println!(
                    "Running as a VM host only (--no-linux-vm): Docker and Kubernetes are disabled."
                );
            }
            println!("Press Ctrl+C to stop.");

            Ok(())
        })
        .await?;

        Ok(ReadyDaemon {
            ctx: self.ctx,
            handles: self.handles,
        })
    }

    async fn admit_host_and_start_system(&self) -> Result<()> {
        // Part of the Machine host: the Sandbox API reaches the host
        // location from admission on, whatever the System VM does.
        #[cfg(target_os = "macos")]
        crate::host_sandboxes::start(&self.ctx, &self.runtime);
        self.ctx
            .host_runtime
            .set(Arc::clone(&self.runtime))
            .map_err(|_| anyhow::anyhow!("Machine host already admitted"))?;
        self.ctx
            .setup_state
            .set_phase(SetupPhase::Ready, "Daemon ready");
        let ctx = Arc::clone(&self.ctx);
        let runtime = Arc::clone(&self.runtime);
        let assets = self.assets;
        self.ctx
            .system_service
            .start(async move { super::system::run(ctx, runtime, assets).await })
            .await;
        Ok(())
    }
}

async fn record_startup_phase<T, F>(phase: &'static str, future: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let started = Instant::now();
    let result = future.await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match &result {
        Ok(_) => info!(startup_phase = phase, elapsed_ms, "Startup phase complete"),
        Err(error) => warn!(startup_phase = phase, elapsed_ms, %error, "Startup phase failed"),
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcbox_api::SetupState;
    use arcbox_connect::v1::system_runtime_status::State;
    use arcbox_core::Config;
    use clap::Parser as _;
    use std::{pin::pin, task::Poll, time::Duration};
    use tokio::sync::oneshot;

    async fn fixture() -> (tempfile::TempDir, RuntimeServicesStarted) {
        let directory = tempfile::tempdir().unwrap();
        let args = DaemonArgs::parse_from([
            "arcbox-daemon",
            "--profile",
            "development",
            "--data-dir",
            directory.path().to_str().unwrap(),
            "--no-linux-vm",
            "--no-mount-nfs",
        ]);
        let handles = StartupHandles::new(Arc::new(SetupState::new()));
        let early = init_early(args, handles).await.unwrap();
        let ctx = Arc::new(acquire_lock(early).await.unwrap());
        let mut config = Config::for_test(directory.path());
        config.vm.autostart = false;
        let assets = assets::prepare(&config).await.unwrap();
        let runtime = Arc::new(Runtime::new(config).unwrap());
        runtime.prepare_host().await.unwrap();
        assert!(runtime.machine_manager().list().is_empty());
        let stage = RuntimeServicesStarted {
            ctx,
            runtime,
            assets,
            handles: ServiceHandles {
                dns_port: 0,
                grpc: tokio::spawn(async {}),
                ssh: None,
            },
        };
        (directory, stage)
    }

    #[tokio::test]
    async fn host_admission_precedes_pending_system_task_start() {
        let (_directory, stage) = fixture().await;
        let ctx = Arc::clone(&stage.ctx);
        let (release, pending) = oneshot::channel();
        ctx.system_service
            .start(async move { pending.await.map_err(Into::into) })
            .await;
        {
            let mut joining = pin!(ctx.system_service.join());
            assert!(matches!(futures::poll!(&mut joining), Poll::Pending));
            let mut admitting = pin!(stage.admit_host_and_start_system());
            assert!(matches!(futures::poll!(&mut admitting), Poll::Pending));
            assert!(Arc::ptr_eq(ctx.host_runtime.get().unwrap(), &stage.runtime));
            assert_eq!(ctx.setup_state.current().phase, SetupPhase::Ready);
            assert_eq!(
                ctx.setup_state.current().system_runtime.state,
                State::StateUnspecified
            );

            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                joining.await.unwrap();
                admitting.await.unwrap();
                ctx.system_service.join().await.unwrap();
            })
            .await
            .unwrap();
        }
        assert_eq!(
            ctx.setup_state.current().system_runtime.state,
            State::Disabled
        );
        ctx.shutdown.cancel();
        stage.handles.grpc.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_host_admission_does_not_start_a_late_system_task() {
        let (_directory, stage) = fixture().await;
        let ctx = Arc::clone(&stage.ctx);
        let (release, pending) = oneshot::channel();
        ctx.system_service
            .start(async move { pending.await.map_err(Into::into) })
            .await;
        let mut joining = pin!(ctx.system_service.join());
        assert!(matches!(futures::poll!(&mut joining), Poll::Pending));
        {
            let mut admitting = pin!(stage.admit_host_and_start_system());
            assert!(matches!(futures::poll!(&mut admitting), Poll::Pending));
            assert!(ctx.host_runtime.get().is_some());
            ctx.shutdown.cancel();
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), joining)
            .await
            .unwrap()
            .unwrap();
        ctx.system_service.join().await.unwrap();
        assert_eq!(
            ctx.setup_state.current().system_runtime.state,
            State::StateUnspecified
        );
        stage.handles.grpc.await.unwrap();
    }
}

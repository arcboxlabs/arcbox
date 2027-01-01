//! Graceful shutdown: signal handling, connection drain, cleanup.
//!
//! First signal triggers graceful shutdown with visible feedback.
//! Second signal force-quits: skips the VM graceful stop but still runs
//! full cleanup (port forwarding, network manager, routes, sockets).
//!
//! Signals arriving before startup completes are handled by
//! [`interrupt_startup`] — `main::run` installs a single persistent
//! [`ShutdownSignals`] watcher before startup begins so a mid-boot SIGTERM
//! cannot fall through to the default disposition or be dropped across the
//! startup-to-shutdown handoff.

#[cfg(test)]
mod tests;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arcbox_core::Runtime;
use arcbox_docker::DockerContextManager;
use tokio::signal;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::context::{DaemonContext, ServiceHandles, StartupHandles, SystemServiceHandles};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a startup interrupt waits for a graceful runtime stop before
/// force-killing the VM. A boot in flight parks graceful `Stop` behind
/// itself in the VM lifecycle actor, so an unbounded wait could last the
/// whole boot timeout — longer than launchd's own SIGKILL patience.
const STARTUP_ABORT_GRACE: Duration = Duration::from_secs(10);

/// Persistent OS shutdown-signal watcher installed once for the daemon's
/// lifetime.
///
/// Installs SIGINT and SIGTERM handlers synchronously and forwards every
/// delivery onto a monotonic counter so no signal can be dropped while
/// `start()` runs synchronously or during the handoff into [`run`].
///
/// Advancing `consumed` only when a wait resolves keeps [`Self::wait_for_next`]
/// cancel-safe across `tokio::select!`: if `start()` finishes after a signal
/// arrived and drops the startup wait future, [`run`] still observes that
/// signal immediately, while a subsequent wait in [`stop_runtime`] still waits
/// for a second signal.
pub struct ShutdownSignals {
    rx: watch::Receiver<u64>,
    consumed: u64,
}

impl ShutdownSignals {
    /// Installs the process-wide SIGINT/SIGTERM listeners and spawns the
    /// forwarding task.
    pub fn install() -> Result<Self> {
        let (tx, rx) = watch::channel(0u64);

        #[cfg(unix)]
        {
            let mut sigint = signal::unix::signal(signal::unix::SignalKind::interrupt())
                .context("Failed to install SIGINT handler")?;
            let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
                .context("Failed to install SIGTERM handler")?;

            drop(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = tx.closed() => break,
                        Some(()) = sigint.recv() => {}
                        Some(()) = sigterm.recv() => {}
                        else => break,
                    }
                    tx.send_modify(|count| *count = count.saturating_add(1));
                }
            }));
        }

        #[cfg(not(unix))]
        {
            drop(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = tx.closed() => break,
                        res = signal::ctrl_c() => {
                            if res.is_err() {
                                break;
                            }
                        }
                    }
                    tx.send_modify(|count| *count = count.saturating_add(1));
                }
            }));
        }

        Ok(Self { rx, consumed: 0 })
    }

    #[cfg(test)]
    pub(crate) fn from_receiver(rx: watch::Receiver<u64>) -> Self {
        Self { rx, consumed: 0 }
    }

    /// Waits until a signal arrives that has not yet been consumed, then
    /// marks all signals observed so far as consumed.
    ///
    /// Cancel-safe: dropping the future before it resolves leaves `consumed`
    /// unchanged so a later `wait_for_next` still observes the pending signal.
    pub async fn wait_for_next(&mut self) {
        let current = *self.rx.borrow_and_update();
        if current > self.consumed {
            self.consumed = current;
            return;
        }
        while self.rx.changed().await.is_ok() {
            let current = *self.rx.borrow_and_update();
            if current > self.consumed {
                self.consumed = current;
                return;
            }
        }
        // Never spuriously trigger shutdown if the forwarding task exits.
        std::future::pending::<()>().await;
    }
}

/// Waits for a shutdown signal, drains services, and cleans up.
pub async fn run(
    ctx: Arc<DaemonContext>,
    mut handles: ServiceHandles,
    mut signals: ShutdownSignals,
) -> Result<()> {
    tokio::select! {
        biased;
        () = signals.wait_for_next() => {}
        () = ctx.shutdown.cancelled() => {
            warn!("internal safety condition requested daemon shutdown");
        }
    }
    ctx.rpc_calls.close();
    println!("Finishing active operations before stopping VMs...");
    info!("Shutdown signal received, draining connections...");

    // Keep the NFS proxy and guest alive until macOS has detached the mount.
    // Cutting either connection first triggers its interrupted-server alert.
    // The machine mounts go first for the same reason: their servers are
    // the machines `stop_runtime` is about to stop.
    crate::nfs_mount::cleanup(&ctx).await;
    crate::machine_mount::cleanup().await;
    let disconnected = close_guest_connections(&ctx.early_runtime);
    ctx.shutdown.cancel();
    if let Err(error) = ctx.system_service.join().await {
        warn!(%error, "System startup service cleanup failed");
    }
    if let Err(error) = ctx.resolver_service.join().await {
        warn!(%error, "resolver service cleanup failed");
    }
    if let Err(error) = ctx.dns_service.join().await {
        warn!(%error, "DNS service cleanup failed");
    }
    if let Err(error) = ctx.guest_trust_service.join().await {
        warn!(%error, "guest trust service cleanup failed");
    }
    if let Err(error) = ctx.web_index_service.join().await {
        warn!(%error, "web index service cleanup failed");
    }
    if let Err(error) = ctx.tls_signer.join().await {
        warn!(%error, "TLS signer cleanup failed");
    }
    if let Err(error) = ctx.machine_web_service.join().await {
        warn!(%error, "machine web service cleanup failed");
    }
    if let Err(error) = ctx.https_access_service.join().await {
        warn!(%error, "HTTPS access service cleanup failed");
    }
    if let Err(error) = ctx.kubernetes_lb_service.join().await {
        warn!(%error, "Kubernetes LoadBalancer service cleanup failed");
    }

    drain(&mut handles).await;
    ctx.rpc_calls.wait().await;
    #[cfg(target_os = "macos")]
    crate::host_sandboxes::shutdown(&ctx).await;

    let stopped = match ctx.early_runtime.get() {
        Some(runtime) => stop_runtime(Arc::clone(runtime), None, &mut signals).await,
        None => RuntimeStop::Graceful(Ok(())),
    };

    cleanup(&ctx).await;
    info!("ArcBox daemon stopped");

    stopped.finish()?;
    disconnected
}

fn close_guest_connections(runtime: &arcbox_api::SharedRuntime) -> Result<()> {
    if let Some(runtime) = runtime.get() {
        runtime
            .machine_manager()
            .close_agent_connections()
            .context("Failed to interrupt guest agent connections")?;
    }
    Ok(())
}

enum RuntimeStop {
    Graceful(Result<()>),
    Forced(Result<()>),
}

impl RuntimeStop {
    /// Report the result only after the caller completes daemon cleanup.
    fn finish(self) -> Result<()> {
        match self {
            Self::Graceful(result) => result,
            Self::Forced(result) => {
                if let Err(error) = &result {
                    tracing::error!(?error, "Runtime shutdown failed");
                    eprintln!("Runtime shutdown failed: {error:#}");
                }
                // An abandoned graceful task can block runtime drop. Preserve direct exit.
                std::process::exit(i32::from(result.is_err()));
            }
        }
    }
}

/// Stops the runtime, racing the graceful stop against a second signal
/// and an optional `grace` deadline.
///
/// `runtime.shutdown()` sends a vsock shutdown RPC and blocks waiting for
/// the VM to stop, so it runs in its own task — otherwise `select!` could
/// not poll the signal branch. On a forced stop (second signal, deadline,
/// or a panicked graceful task — the VM state is then unknown),
/// `shutdown_force` does everything except the graceful VM stop: port
/// forwarding, force VM kill, other machines, network manager.
///
/// Retains shutdown errors and task panics until daemon cleanup completes.
/// A forced result must exit directly because the graceful task can remain blocked.
async fn stop_runtime(
    runtime: Arc<Runtime>,
    grace: Option<Duration>,
    signals: &mut ShutdownSignals,
) -> RuntimeStop {
    println!("Stopping VMs... (press Ctrl+C again to force shutdown)");
    let graceful_runtime = Arc::clone(&runtime);
    stop_runtime_with(
        async move { graceful_runtime.shutdown().await.map_err(Into::into) },
        async move { runtime.shutdown_force().await.map_err(Into::into) },
        signals.wait_for_next(),
        grace,
    )
    .await
}

async fn stop_runtime_with(
    graceful: impl Future<Output = Result<()>> + Send + 'static,
    force: impl Future<Output = Result<()>> + Send + 'static,
    signal: impl Future<Output = ()>,
    grace: Option<Duration>,
) -> RuntimeStop {
    let graceful = tokio::spawn(graceful);
    let graceful = async move {
        match grace {
            Some(limit) => tokio::time::timeout(limit, graceful)
                .await
                .map_err(|_| limit),
            None => Ok(graceful.await),
        }
    };

    let graceful_error = tokio::select! {
        result = graceful => match result {
            Ok(Ok(result)) => return RuntimeStop::Graceful(result),
            Ok(Err(error)) => Some(anyhow::Error::from(error).context("Runtime shutdown task failed")),
            Err(limit) => {
                warn!(
                    "Graceful stop did not finish within {}s, forcing",
                    limit.as_secs()
                );
                None
            }
        },
        () = signal => {
            println!("Force shutting down...");
            warn!("Second signal received, forcing shutdown");
            None
        }
    };

    let forced = tokio::spawn(force)
        .await
        .context("Forced runtime shutdown task failed")
        .and_then(std::convert::identity);
    let result = match (graceful_error, forced) {
        (None, result) => result,
        (Some(error), Ok(())) => Err(error),
        (Some(error), Err(forced)) => {
            Err(error.context(format!("Forced runtime shutdown also failed: {forced:#}")))
        }
    };
    RuntimeStop::Forced(result)
}

async fn cleanup(ctx: &DaemonContext) {
    if ctx.docker_integration {
        if let Ok(ctx_manager) = DockerContextManager::new(ctx.layout.docker_socket.clone()) {
            let _ = ctx_manager.disable();
        }
    }

    // Retry if shutdown raced a mount that was still being established.
    crate::nfs_mount::cleanup(ctx).await;
    crate::machine_mount::cleanup().await;

    cleanup_container_route(ctx.container_network_lease_slot.get()).await;

    remove_sockets(ctx);
}

async fn cleanup_container_route(lease: Option<&crate::startup::ContainerNetworkLease>) {
    if let Some(lease) = lease
        && let Err(error) = lease.cleanup_route().await
    {
        warn!(%error, "failed to remove isolated container route");
    }
}

fn remove_sockets(ctx: &DaemonContext) {
    for path in [&ctx.layout.docker_socket, &ctx.layout.grpc_socket] {
        if let Err(e) = std::fs::remove_file(path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!("Failed to remove socket {}: {}", path.display(), e);
            }
        }
    }

    // daemon.lock is deliberately kept on disk — the flock is released
    // automatically when the process exits, and the next daemon reuses the
    // file. Removing it would race with a concurrent startup.
}

/// Tears down a daemon whose startup was interrupted by a signal.
///
/// The startup future has been dropped at an await point, but a VM that
/// began booting lives on in its lifecycle tasks — reach it through the
/// pre-pipeline [`StartupHandles`] and stop it so no orphaned VM or
/// Virtualization.framework helper keeps holding disk images.
///
/// Mirrors [`run`]'s two-signal contract: the graceful stop is bounded by
/// [`STARTUP_ABORT_GRACE`] (or cut short by a second signal), then the VM
/// is force-killed.
pub async fn interrupt_startup(
    handles: &StartupHandles,
    signals: &mut ShutdownSignals,
) -> Result<()> {
    handles.rpc_calls.close();
    println!("Finishing startup cleanup before stopping VMs...");
    info!("Shutdown signal received during startup, aborting");

    // Publish the cause on the setup stream, then give already-connected
    // WatchSetupStatus clients a moment to flush before the gRPC server
    // (which observes the cancellation token) shuts down.
    handles
        .setup_state
        .set_failed("startup interrupted by shutdown signal");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let disconnected = close_guest_connections(&handles.early_runtime);
    handles.shutdown.cancel();
    if let Err(error) = handles.system_service.join().await {
        warn!(%error, "System startup service cleanup failed");
    }
    if let Err(error) = handles.resolver_service.join().await {
        warn!(%error, "resolver service cleanup failed during startup cancellation");
    }
    if let Err(error) = handles.dns_service.join().await {
        warn!(%error, "DNS service cleanup failed during startup cancellation");
    }
    if let Err(error) = handles.guest_trust_service.join().await {
        warn!(%error, "guest trust service cleanup failed during startup cancellation");
    }
    if let Err(error) = handles.web_index_service.join().await {
        warn!(%error, "web index service cleanup failed during startup cancellation");
    }
    if let Err(error) = handles.tls_signer.join().await {
        warn!(%error, "TLS signer cleanup failed during startup cancellation");
    }
    if let Err(error) = handles.machine_web_service.join().await {
        warn!(%error, "machine web service cleanup failed during startup cancellation");
    }
    if let Err(error) = handles.https_access_service.join().await {
        warn!(%error, "HTTPS access service cleanup failed during startup cancellation");
    }
    if let Err(error) = handles.kubernetes_lb_service.join().await {
        warn!(%error, "Kubernetes LoadBalancer service cleanup failed during startup cancellation");
    }

    handles.rpc_calls.wait().await;

    // `early_runtime` is filled before the VM boots, so it covers every
    // window in which a VM can exist; empty means nothing to tear down.
    let Some(runtime) = handles.early_runtime.get() else {
        info!("ArcBox daemon stopped");
        return Ok(());
    };
    let stopped = stop_runtime(Arc::clone(runtime), Some(STARTUP_ABORT_GRACE), signals).await;

    cleanup_container_route(handles.container_network_lease.get()).await;

    info!("ArcBox daemon stopped");

    stopped.finish()?;
    disconnected
}

/// Force-cleans a runtime after the startup pipeline itself returns an error.
///
/// There is no healthy service to preserve at this point. A forced stop avoids
/// leaving Virtualization.framework helpers or disk holders behind while still
/// letting the original startup error reach the caller.
pub async fn abort_failed_startup(handles: &StartupHandles) {
    handles.rpc_calls.close();
    if let Err(error) = close_guest_connections(&handles.early_runtime) {
        warn!(%error, "guest agent connection cleanup failed after startup error");
    }
    handles.shutdown.cancel();
    if let Err(error) = handles.system_service.join().await {
        warn!(%error, "System startup service cleanup failed");
    }
    if let Err(error) = handles.resolver_service.join().await {
        warn!(%error, "resolver service cleanup failed after startup error");
    }
    if let Err(error) = handles.dns_service.join().await {
        warn!(%error, "DNS service cleanup failed after startup error");
    }
    if let Err(error) = handles.guest_trust_service.join().await {
        warn!(%error, "guest trust service cleanup failed after startup error");
    }
    if let Err(error) = handles.web_index_service.join().await {
        warn!(%error, "web index service cleanup failed after startup error");
    }
    if let Err(error) = handles.tls_signer.join().await {
        warn!(%error, "TLS signer cleanup failed after startup error");
    }
    if let Err(error) = handles.machine_web_service.join().await {
        warn!(%error, "machine web service cleanup failed after startup error");
    }
    if let Err(error) = handles.https_access_service.join().await {
        warn!(%error, "HTTPS access service cleanup failed after startup error");
    }
    if let Err(error) = handles.kubernetes_lb_service.join().await {
        warn!(%error, "Kubernetes LoadBalancer service cleanup failed after startup error");
    }
    handles.rpc_calls.wait().await;
    if let Some(runtime) = handles.early_runtime.get() {
        if let Err(error) = runtime.shutdown_force().await {
            warn!(%error, "failed to force-clean runtime after startup error");
        }
    }
    cleanup_container_route(handles.container_network_lease.get()).await;
}

async fn drain(handles: &mut ServiceHandles) {
    let tasks = std::iter::once(&mut handles.grpc).chain(handles.ssh.as_mut());
    drain_servers(tasks).await;
}

/// Drains System listeners before dependent services and Runtime stop.
pub async fn drain_system(handles: &mut SystemServiceHandles) {
    let tasks = handles
        .docker
        .iter_mut()
        .chain(handles.kubernetes_proxy.iter_mut())
        .chain(handles.route_guard.iter_mut());
    drain_servers(tasks).await;
}

async fn drain_servers<'a>(tasks: impl Iterator<Item = &'a mut tokio::task::JoinHandle<()>>) {
    let mut tasks: Vec<_> = tasks.collect();
    if tokio::time::timeout(DRAIN_TIMEOUT, async {
        for task in &mut tasks {
            let _ = (&mut **task).await;
        }
    })
    .await
    .is_err()
    {
        warn!(
            "Server drain timed out after {}s, aborting remaining tasks",
            DRAIN_TIMEOUT.as_secs()
        );
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            if !task.is_finished() {
                let _ = task.await;
            }
        }
    }
}

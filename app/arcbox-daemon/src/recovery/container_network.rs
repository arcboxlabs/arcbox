//! Recovers container DNS and listeners from a complete guest snapshot.

use std::sync::Arc;

use anyhow::Result;
use arcbox_core::Runtime;
use arcbox_core::runtime::SnapshotCommit;
use tracing::{info, warn};

/// Re-registers DNS entries and port forwarding for all running containers.
///
/// Reports nothing about VM liveness: `services::vm_running_loop` owns
/// `SetupStatus.vm_running` and follows the lifecycle across restarts, which
/// a one-shot observation made here could not.
pub(super) async fn recover_container_networking(runtime: &Arc<Runtime>) -> Result<()> {
    use arcbox_docker::guest_query;
    use arcbox_docker::proxy::{GuestHttpClient, VsockConnector};

    let Some(snapshot) = runtime.capture_container_snapshot().await? else {
        return Ok(());
    };
    let client = GuestHttpClient::new(Arc::new(VsockConnector::new(Arc::clone(runtime))));
    let running = guest_query::running_container_snapshot(&client).await?;
    if let SnapshotCommit::Committed(summary) = snapshot.commit(&running).await? {
        if summary.failed_bindings == 0 {
            info!(
                containers = running.len(),
                "Recovered networking for running containers"
            );
        } else {
            warn!(
                containers = running.len(),
                failed_bindings = summary.failed_bindings,
                "Recovered networking for running containers with port bind conflicts; \
                 conflicting ports will retry with backoff"
            );
        }
    }
    Ok(())
}

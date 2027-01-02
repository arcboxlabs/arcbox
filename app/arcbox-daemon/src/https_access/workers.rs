//! Runs independent System and machine observers through joined cancellation.

use std::{future::Future, sync::Arc};

use anyhow::Result;
use arcbox_api::HttpsAccess;
use arcbox_core::Runtime;
use arcbox_engine::machine::MachineState;
use arcbox_engine::vm_lifecycle::VmLifecycleState;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{POLL_INTERVAL, RuntimeSource, observe};
use crate::{
    context::DaemonContext,
    guest_workers::{join_services, supervise_machines},
};

/// Starts observation without gating guest readiness on certificate trust.
pub async fn start(ctx: &DaemonContext, runtime: &Arc<Runtime>) {
    let shutdown = ctx.shutdown.child_token();
    let access = ctx.setup_state.https_access.clone();
    let system = observe(
        RuntimeSource(Arc::clone(runtime), runtime.default_machine_name().into()),
        access.clone(),
        runtime.subscribe_system_vm_state(),
        VmLifecycleState::is_ready,
        shutdown.clone(),
    );
    let machines = machines(Arc::clone(runtime), access, shutdown.clone());
    ctx.https_access_service
        .start(run(system, machines, shutdown))
        .await;
}

async fn machines(
    runtime: Arc<Runtime>,
    access: HttpsAccess,
    shutdown: CancellationToken,
) -> Result<()> {
    let mut observers = access.subscribe_observers();
    loop {
        while *observers.borrow_and_update() == 0 {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return Ok(()),
                changed = observers.changed() => if changed.is_err() { return Ok(()); },
            }
        }
        let events = runtime.event_bus().subscribe();
        let names = Arc::clone(&runtime);
        let worker_runtime = Arc::clone(&runtime);
        let worker_access = access.clone();
        let session_shutdown = shutdown.child_token();
        let watch_observers = session_shutdown.clone();
        let mut watch_rx = observers.clone();
        let gate = tokio::spawn(async move {
            loop {
                if *watch_rx.borrow_and_update() == 0 {
                    watch_observers.cancel();
                    break;
                }
                if watch_rx.changed().await.is_err() {
                    break;
                }
            }
        });
        let result = supervise_machines(
            events,
            session_shutdown.clone(),
            POLL_INTERVAL,
            move || {
                names
                    .machine_manager()
                    .list()
                    .into_iter()
                    .filter(|machine| {
                        machine.state == MachineState::Running
                            && machine.distro.is_some()
                            && machine.name != names.default_machine_name()
                    })
                    .map(|machine| machine.name)
                    .collect()
            },
            move |name, changed, worker_shutdown| {
                let observation = observe(
                    RuntimeSource(Arc::clone(&worker_runtime), name),
                    worker_access.clone(),
                    changed,
                    |()| true,
                    worker_shutdown,
                );
                async move {
                    observation.await;
                    Ok(())
                }
            },
        )
        .await;
        session_shutdown.cancel();
        gate.abort();
        let _ = gate.await;
        result?;
        if shutdown.is_cancelled() {
            return Ok(());
        }
    }
}

pub(super) async fn run(
    system: impl Future<Output = ()> + Send + 'static,
    machines: impl Future<Output = Result<()>> + Send + 'static,
    shutdown: CancellationToken,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        system.await;
        Ok(())
    });
    tasks.spawn(machines);
    join_services(tasks, shutdown).await
}

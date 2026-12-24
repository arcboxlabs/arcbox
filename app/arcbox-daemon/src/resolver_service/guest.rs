//! Delivers complete instance authority to one physical System VM and joins each connection.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use arcbox_connect::v1::{
    InstanceAuthorityRoot, ReplaceInstanceAuthorityRequest, instance_authority_root::Target,
};
use arcbox_core::Runtime;
use arcbox_dns::registry::InstanceTarget;
use arcbox_engine::agent_client::{AgentClient, InstanceAuthoritySession};
use arcbox_engine::vm_lifecycle::VmLifecycleState;
use arcbox_net::NetworkManager;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::retry::RetryState;

const IDENTITY_CHECK_INTERVAL: Duration = Duration::from_secs(30);

pub(super) async fn run(runtime: Arc<Runtime>, shutdown: CancellationToken) {
    let mut vm = runtime.subscribe_system_vm_state();
    let mut retry = RetryState::new();
    while !shutdown.is_cancelled() {
        let delay = if let Ok(expected) = runtime.container_network_incarnation() {
            // Dropping this future detaches the native connect task, so await it during cancellation.
            let result = match runtime
                .connect_system_agent_expected(expected.clone())
                .await
            {
                Ok(client) if !shutdown.is_cancelled() => {
                    connected_with_retry(
                        client,
                        runtime.network_manager(),
                        &shutdown,
                        vm.clone(),
                        || {
                            ensure!(
                                runtime.container_network_incarnation()? == expected,
                                "System VM changed during authority delivery"
                            );
                            Ok(())
                        },
                        &mut retry,
                    )
                    .await
                }
                Ok(_) => return,
                Err(error) => Err(error.into()),
            };
            match result {
                Ok(()) => IDENTITY_CHECK_INTERVAL,
                Err(_) if shutdown.is_cancelled() => return,
                Err(error) if runtime.container_network_incarnation().is_err() => {
                    tracing::debug!(%error, "guest authority connection ended with the VM");
                    retry.reset();
                    IDENTITY_CHECK_INTERVAL
                }
                Err(error) => {
                    let decision = retry.record_failure(&error);
                    if decision.should_warn {
                        tracing::warn!(
                            %error,
                            retry_secs = decision.delay.as_secs(),
                            "guest authority connection ended; retrying"
                        );
                    } else {
                        tracing::debug!(
                            %error,
                            retry_secs = decision.delay.as_secs(),
                            "guest authority connection ended; retrying"
                        );
                    }
                    decision.delay
                }
            }
        } else {
            retry.reset();
            IDENTITY_CHECK_INTERVAL
        };
        tokio::select! {
            () = shutdown.cancelled() => return,
            changed = vm.changed() => if changed.is_err() { return; },
            () = tokio::time::sleep(delay) => {}
        }
    }
}

#[cfg(test)]
async fn connected(
    client: AgentClient,
    manager: &NetworkManager,
    shutdown: &CancellationToken,
    vm: watch::Receiver<VmLifecycleState>,
    current: impl Fn() -> Result<()> + Send + Sync,
) -> Result<()> {
    let mut retry = RetryState::new();
    connected_with_retry(client, manager, shutdown, vm, current, &mut retry).await
}

async fn connected_with_retry(
    client: AgentClient,
    manager: &NetworkManager,
    shutdown: &CancellationToken,
    mut vm: watch::Receiver<VmLifecycleState>,
    current: impl Fn() -> Result<()> + Send + Sync,
    retry: &mut RetryState,
) -> Result<()> {
    current()?;
    let (mut session, mut coordinator) = client.instance_authority()?;
    let mut completed = false;
    let result = tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(()),
        result = &mut coordinator => {
            completed = true;
            result.context("guest authority coordinator failed")?.map_err(Into::into)
        }
        result = async {
            loop {
                current()?;
                tokio::select! {
                    changed = vm.changed() => changed?,
                    () = tokio::time::sleep(IDENTITY_CHECK_INTERVAL) => {}
                }
            }
        } => result,
        result = drive(&mut session, manager, &current, retry) => result,
    };
    drop(session);
    if !completed {
        coordinator
            .await
            .context("guest authority cleanup failed")??;
    }
    result
}

async fn drive(
    session: &mut InstanceAuthoritySession,
    manager: &NetworkManager,
    current: &(impl Fn() -> Result<()> + Sync),
    retry: &mut RetryState,
) -> Result<()> {
    let mut changes = manager.subscribe_dns_registry();
    session.opened().await?;
    current()?;
    let mut acknowledged = None;
    loop {
        changes.borrow_and_update();
        let snapshot = snapshot(manager);
        if acknowledged != Some(snapshot.authority_revision) {
            current()?;
            let revision = snapshot.authority_revision;
            session.replace(snapshot).await?;
            current()?;
            if acknowledged.replace(revision).is_none() && retry.record_success() {
                tracing::info!("guest authority connection recovered");
            }
            continue;
        }
        changes.changed().await?;
    }
}

fn snapshot(manager: &NetworkManager) -> ReplaceInstanceAuthorityRequest {
    let registry = manager.dns_registry();
    let registry = registry.read().expect("DNS registry lock poisoned");
    let (authority_revision, roots) = registry.instance_authorities();
    ReplaceInstanceAuthorityRequest {
        authority_revision,
        roots: roots
            .iter()
            .map(|root| {
                let (target, dns_port) = match root.target {
                    InstanceTarget::Current => (Target::Current, 0),
                    InstanceTarget::Other { port } => (Target::Other, u32::from(port)),
                    InstanceTarget::Unavailable => (Target::Unavailable, 0),
                };
                InstanceAuthorityRoot {
                    root: root.root.to_string(),
                    target: target.into(),
                    dns_port,
                    ..Default::default()
                }
            })
            .collect(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;

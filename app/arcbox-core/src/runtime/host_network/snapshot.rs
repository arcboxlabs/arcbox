//! Commits a complete guest observation only while its host generation remains current.

use super::*;
use std::collections::HashSet;
use std::time::Duration;

/// Validated inspect metadata and parsed host bindings from the same guest response.
#[derive(Clone)]
pub struct ContainerNetwork {
    /// Canonical container identity, names, and addresses.
    pub metadata: ContainerMetadata,
    /// Host address, host port, container port, and protocol.
    pub bindings: Vec<(String, u16, u16, String)>,
}

/// Summary of host port-binding health after a committed container snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotCommitSummary {
    /// Number of desired container port bindings currently unbound due to host bind errors.
    pub failed_bindings: usize,
    /// Earliest remaining duration until a failed binding is eligible for retry, if any.
    pub next_retry_in: Option<Duration>,
}

/// Outcome of committing a complete guest container networking snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotCommit {
    /// Skipped because a concurrent host mutation invalidated the snapshot.
    Skipped,
    /// Snapshot committed (possibly with isolated per-binding port bind failures).
    Committed(SnapshotCommitSummary),
}

impl SnapshotCommit {
    /// Returns whether the snapshot was committed.
    #[must_use]
    pub const fn is_committed(&self) -> bool {
        matches!(self, Self::Committed(_))
    }

    /// Returns the commit summary when committed, or `None` when skipped.
    #[must_use]
    pub const fn summary(&self) -> Option<SnapshotCommitSummary> {
        match self {
            Self::Skipped => None,
            Self::Committed(summary) => Some(*summary),
        }
    }
}

/// Pins a complete guest query to an idle host generation and physical VM.
pub struct HostNetworkSnapshot<'a> {
    runtime: &'a Runtime,
    vm: VmIncarnation,
    generation: u64,
}

impl Runtime {
    /// Captures a query boundary, or skips while a guest mutation remains in flight.
    ///
    /// # Errors
    /// Returns an error if host admission closed or the physical VM is unavailable.
    pub async fn capture_container_snapshot(&self) -> Result<Option<HostNetworkSnapshot<'_>>> {
        let _commit = self.host_network.commit.lock().await;
        let vm = self.container_network_incarnation()?;
        let activity = self
            .host_network
            .activity
            .lock()
            .map_err(|_| CoreError::LockPoisoned)?;
        activity.check_open()?;
        Ok((activity.active == 0).then_some(HostNetworkSnapshot {
            runtime: self,
            vm,
            generation: activity.generation,
        }))
    }
}

impl HostNetworkSnapshot<'_> {
    /// Replaces Docker host state after a complete validated query.
    ///
    /// Returns [`SnapshotCommit::Skipped`] if a local mutation invalidated the query.
    /// Per-binding host port bind failures (such as `EADDRINUSE`) are isolated with
    /// exponential backoff so healthy containers, exited-container teardown, and
    /// DNS/alias updates are never head-of-line blocked.
    ///
    /// # Errors
    /// Returns an error if admission closes, the physical VM changes, or a fatal
    /// listener-slot error occurs.
    pub async fn commit(self, containers: &[ContainerNetwork]) -> Result<SnapshotCommit> {
        let runtime = self.runtime;
        let mut commit = runtime.host_network.commit.lock().await;
        {
            let mut activity = runtime
                .host_network
                .activity
                .lock()
                .map_err(|_| CoreError::LockPoisoned)?;
            activity.check_open()?;
            if activity.active != 0 || activity.generation != self.generation {
                return Ok(SnapshotCommit::Skipped);
            }
            activity.advance();
            activity.check_open()?;
        }
        self.with_live_vm(|| ())?;
        runtime
            .prepare_container_incarnation(&mut commit, &self.vm)
            .await?;
        let desired: HashSet<_> = containers.iter().map(|c| c.metadata.id.as_str()).collect();
        let registered = runtime.registered_container_ids().await;
        let now = tokio::time::Instant::now();
        let result = async {
            for id in registered
                .iter()
                .filter(|id| !desired.contains(id.as_str()))
            {
                self.with_live_vm(|| ())?;
                let freed = runtime.container_bound_ports(id).await;
                runtime.clear_container_ports(&self.vm, id).await?;
                commit.bind_backoff.clear_container(id);
                commit.bind_backoff.reset_ports(&freed, now);
                tracing::info!(
                    container_id = %id,
                    "reconciler tearing down host networking for a container no longer running"
                );
            }
            let mut desired_bind_keys = HashSet::new();
            for container in containers {
                self.with_live_vm(|| ())?;
                if container.bindings.is_empty() {
                    let freed = runtime.container_bound_ports(&container.metadata.id).await;
                    runtime
                        .clear_container_ports(&self.vm, &container.metadata.id)
                        .await?;
                    commit.bind_backoff.clear_container(&container.metadata.id);
                    commit.bind_backoff.reset_ports(&freed, now);
                } else {
                    let keys = runtime
                        .reconcile_container_ports(
                            &self.vm,
                            &container.metadata.id,
                            &container.bindings,
                            &mut commit.bind_backoff,
                            now,
                        )
                        .await?;
                    desired_bind_keys.extend(keys);
                }
            }
            commit.bind_backoff.retain_keys(&desired_bind_keys);
            let mut aliases = runtime.container_aliases.write().await;
            self.with_live_vm(|| {
                let mut registry = runtime
                    .dns_registry
                    .write()
                    .expect("DNS registry lock poisoned");
                let obsolete: Vec<_> = registry
                    .owners()
                    .filter(|id| Runtime::is_container_dns_owner(id) && !desired.contains(id))
                    .map(str::to_owned)
                    .collect();
                for id in obsolete {
                    registry.remove(&id);
                }
                aliases.clear();
                for container in containers {
                    let container = &container.metadata;
                    let claims = container.claims(&runtime.config.network.dns_domain, "container");
                    let address = container.primary_ipv4().map(std::net::IpAddr::V4);
                    let changed = registry.get(&container.id).is_none_or(|entry| {
                        entry.claims != claims.claims || entry.address != address
                    });
                    registry
                        .replace(container.id.clone(), claims.claims, address)
                        .expect("runtime claims retain their registration owner");
                    if changed {
                        Runtime::log_container_dns_warnings(container, &claims.warnings);
                    }
                    aliases.insert(container.name.clone(), container.id.clone());
                }
                runtime.network_manager.replace_dns_projection(&registry);
            })?;
            let (failed_bindings, next_retry_in) = commit.bind_backoff.summary(now);
            Ok(SnapshotCommitSummary {
                failed_bindings,
                next_retry_in,
            })
        }
        .await;
        match result {
            Ok(summary) => Ok(SnapshotCommit::Committed(summary)),
            Err(mut error) => {
                if self.with_live_vm(|| ()).is_err() {
                    for id in desired {
                        if let Err(cleanup) = runtime.clear_container_ports(&self.vm, id).await {
                            error = CoreError::invalid_state(format!(
                                "{error}; port cleanup failed for {id}: {cleanup}"
                            ));
                        }
                    }
                }
                Err(error)
            }
        }
    }

    fn with_live_vm<T>(&self, publish: impl FnOnce() -> T) -> Result<T> {
        self.runtime.with_host_network_incarnation(
            self.runtime.default_machine_name(),
            &self.vm,
            publish,
        )
    }
}

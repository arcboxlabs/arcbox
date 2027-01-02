//! The Sandbox API over a [`ComputerManager`].
//!
//! Translates between the `sandbox_v1` protobuf types (from
//! `arcbox-connect`) and the native types of `arcbox-computer-runtime`, and
//! serves them on the agent frame protocol ([`dispatch`]). Lifecycle CRUD
//! lives here; executions, events, file I/O, snapshots and the template
//! catalog live in the submodules.
//!
//! Two composers build one: the System VM's agent for the nested location
//! (Firecracker under KVM, reached over vsock), and the daemon for the host
//! location (VZ or HV, reached over an in-process socket). What differs
//! between them — where DNS names are published, where a `docker:<ref>`
//! image comes from, how ports are forwarded — is the composer's
//! [`SandboxHooks`].

mod cleanup_watch;
mod convert;
mod create_key;
mod create_registry;
pub mod dispatch;
pub mod docker;
mod error;
mod events;
mod execution;
mod files;
pub mod frame;
mod hooks;
mod snapshots;
mod template;
mod templates;
mod window;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use arcbox_computer_runtime::{
    ComputerError, ComputerManager, ComputerMountSpec, ComputerNetworkSpec, ComputerSpec,
    ComputerState, RootfsBuilder,
};
use arcbox_connect::sandbox_v1;
use buffa::Message;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::create_registry::{CreateRegistry, Reserve as CreateReserve};
pub use crate::error::SandboxError;
pub use crate::hooks::{ImageOrigin, SandboxHooks};

const STARTUP_CLEANUP_ID: &str = "$startup";

/// The Sandbox API over one [`ComputerManager`].
pub struct SandboxService {
    hooks: Arc<dyn SandboxHooks>,
    manager: Arc<ComputerManager>,
    creates: Arc<CreateRegistry>,
    operations: SandboxOperationLocks,
    /// Template names with a Build in flight; a second Build on a busy name
    /// errors instead of silently queueing behind a long conversion
    /// (CORE-107). See `templates.rs`.
    template_builds: Mutex<std::collections::HashSet<String>>,
    /// Default rootfs image path; auto-built on first use when missing.
    default_rootfs: String,
    /// Builds template rootfs images and the default image from the
    /// composer's `vm-agent` and busybox.
    rootfs: RootfsBuilder,
}

#[derive(Default)]
struct SandboxOperationLocks {
    entries: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl SandboxOperationLocks {
    async fn lock(&self, id: &str) -> Option<OwnedMutexGuard<()>> {
        if id.is_empty() {
            return None;
        }
        let lock = {
            let mut entries = self.entries.lock().unwrap();
            entries.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = entries.get(id).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(AsyncMutex::new(()));
                entries.insert(id.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        Some(lock.lock_owned().await)
    }
}

impl SandboxService {
    pub async fn lock_operation(&self, id: &str) -> Option<OwnedMutexGuard<()>> {
        self.operations.lock(id).await
    }

    /// A service over `manager`, building rootfs images with `rootfs` and
    /// the default template at `default_rootfs`.
    ///
    /// `manager` should come from
    /// [`ComputerManager::into_shared`], which starts the lifecycle monitor
    /// driving the idle/TTL expiry timers (CORE-21/60).
    #[must_use]
    pub fn new(
        manager: Arc<ComputerManager>,
        rootfs: RootfsBuilder,
        default_rootfs: String,
        hooks: Arc<dyn SandboxHooks>,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            hooks,
            manager,
            creates: Arc::new(CreateRegistry::default()),
            operations: SandboxOperationLocks::default(),
            template_builds: Mutex::new(std::collections::HashSet::new()),
            default_rootfs,
            rootfs,
        });
        service.spawn_create_registry_cleanup();
        service
    }

    /// The manager this service drives.
    #[must_use]
    pub fn manager(&self) -> &Arc<ComputerManager> {
        &self.manager
    }

    /// Release process-local Create responses after their sandbox becomes
    /// terminal. Needs a tokio runtime; without one there is nothing to
    /// release yet.
    fn spawn_create_registry_cleanup(self: &Arc<Self>) {
        use arcbox_connect::sandbox_v1::{SandboxEvent, SandboxEventKind, SandboxEventsRequest};

        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let payload = SandboxEventsRequest::default().encode_to_vec();
        let mut rx = match self.subscribe_events(&payload) {
            Ok(rx) => rx,
            Err(e) => {
                tracing::warn!(error = %e, "create-registry cleanup subscription failed");
                return;
            }
        };
        let svc = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(encoded) = rx.recv().await {
                let Ok(event) = SandboxEvent::decode_from_slice(&encoded) else {
                    continue;
                };
                let Some(svc) = svc.upgrade() else { return };
                if matches!(
                    event.kind.as_known(),
                    Some(
                        SandboxEventKind::Stopped
                            | SandboxEventKind::Removed
                            | SandboxEventKind::Failed
                    )
                ) {
                    svc.clear_stale_completed_create(&event.sandbox_id);
                }
            }
        });
    }

    /// Create a sandbox.
    ///
    /// The request names what boots with an opaque template reference; the
    /// boot recipe (kernel, rootfs, cmdline) is resolved here and never
    /// crosses the API (CORE-54). A `docker:<ref>` template becomes an ext4
    /// image with `vm-agent` in it through the composer's
    /// [`SandboxHooks::image_rootfs`]; the empty template selects the
    /// built-in busybox image, built on first use.
    pub async fn create(
        &self,
        payload: &[u8],
    ) -> Result<sandbox_v1::CreateSandboxResponse, SandboxError> {
        let mut request = sandbox_v1::CreateSandboxRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        self.validate_dns_id(&request.id)?;
        if let Some(net) = request.network.as_option() {
            let canonical = convert::network_spec_from_proto(net)?;
            request.network = Some(convert::network_spec_to_proto(&canonical)).into();
        }
        // Catalog resolution runs BEFORE both idempotency layers: the pinned
        // canonical ref (`name:version@digest`) is substituted into the
        // request itself, so the durable create key AND the in-process
        // registry (which compares whole requests) both diverge on a retry
        // after a Publish changed what the reference means — instead of
        // silently replaying the old content. Template defaults are folded
        // in here too, so the key hashes the effective workload and the
        // `no_default_*` flags need no key-domain change.
        let source = self.resolve_template_source(&mut request)?;
        if create_uses_network(&request) {
            self.manager.wait_startup_cleanup_complete().await;
        }
        let _operation = self.operations.lock(&request.id).await;
        let create_key = crate::create_key::create_key(&request);
        if request.id.is_empty() {
            return self.create_once(request, source, &create_key).await;
        }

        let id = request.id.clone();
        loop {
            self.clear_stale_completed_create(&id);
            match self.creates.reserve(&request).map_err(|_| {
                SandboxError::AlreadyExists(format!(
                    "sandbox '{id}' (id reused for a different create request)"
                ))
            })? {
                CreateReserve::Existing(response) => return Ok(response),
                CreateReserve::Slot(slot) => {
                    let response = self.create_once(request, source, &create_key).await?;
                    slot.commit(&response);
                    return Ok(response);
                }
                CreateReserve::AwaitPending(mut done) => {
                    let _ = done.changed().await;
                }
            }
        }
    }

    /// Classify `request.template` and, for catalog references, pin and
    /// default-merge the request in place (see `create` for why this happens
    /// before the idempotency layers).
    fn resolve_template_source(
        &self,
        request: &mut sandbox_v1::CreateSandboxRequest,
    ) -> Result<templates::TemplateSource, SandboxError> {
        match template::Template::parse(&request.template) {
            Ok(template::Template::Default) => return Ok(templates::TemplateSource::Default),
            Ok(template::Template::DockerImage(image)) => {
                return Ok(templates::TemplateSource::DockerImage(image));
            }
            // Not one of the two local forms — a catalog-shaped reference,
            // whose grammar and existence the catalog itself decides.
            Err(_) => {}
        }
        let resolved = self
            .manager
            .get_template(request.template.trim())
            .map_err(SandboxError::from)?;
        let network_default = self
            .manager
            .template_network_default(&resolved.name, &resolved.entry.version)
            .map_err(SandboxError::from)?;
        templates::validate_template_overrides(request)?;
        request.template = resolved.canonical_ref();
        templates::merge_template_defaults_with_network(
            request,
            &resolved.entry.defaults,
            network_default.as_ref(),
        );
        Ok(templates::TemplateSource::Catalog(Box::new(resolved)))
    }

    async fn create_once(
        &self,
        request: sandbox_v1::CreateSandboxRequest,
        source: templates::TemplateSource,
        create_key: &str,
    ) -> Result<sandbox_v1::CreateSandboxResponse, SandboxError> {
        if !request.id.is_empty()
            && let Some((id, ip_address)) = self
                .manager
                .replay_computer_create(&request.id, create_key)
                .await
                .map_err(SandboxError::from)?
        {
            return Ok(sandbox_v1::CreateSandboxResponse {
                id,
                ip_address,
                state: sandbox_v1::SandboxState::Starting.into(),
                ..Default::default()
            });
        }

        let mut spec = proto_to_spec(request)?;

        // V1 contract: reject declared-but-unimplemented spec fields
        // explicitly instead of silently ignoring them.
        if !spec.mounts.is_empty() {
            return Err(SandboxError::Unsupported(
                "mounts are not supported in Sandbox V1; copy files in with \
                 WriteFile (`abctl sandbox cp`) instead"
                    .into(),
            ));
        }
        if spec.ssh_public_key.is_some() {
            return Err(SandboxError::Unsupported(
                "ssh_public_key is not supported in Sandbox V1; use executions \
                 for interactive access"
                    .into(),
            ));
        }

        spec.rootfs = self.resolve_template(&source).await?;
        if let templates::TemplateSource::Catalog(resolved) = &source {
            // The template's pre-warmed snapshot rides the spec so the
            // manager can restore instead of cold-booting when eligible.
            spec.template_warm =
                resolved
                    .entry
                    .warm
                    .as_ref()
                    .map(|warm| arcbox_computer_runtime::TemplateWarmRef {
                        snapshot_id: warm.snapshot_id.clone(),
                        vcpus: warm.vcpus,
                        memory_mib: warm.memory_mib,
                    });
            spec.ready_probe
                .clone_from(&resolved.entry.defaults.ready_probe);
        }

        let (id, ip_address) = self
            .manager
            .create_computer_keyed(spec, create_key)
            .await
            .map_err(SandboxError::from)?;
        self.register_sandbox_dns(&id, &ip_address)?;
        Ok(sandbox_v1::CreateSandboxResponse {
            id,
            ip_address,
            state: sandbox_v1::SandboxState::Starting.into(),
            ..Default::default()
        })
    }

    /// Resolve a template source to the guest path of a bootable ext4 rootfs.
    async fn resolve_template(
        &self,
        source: &templates::TemplateSource,
    ) -> Result<String, SandboxError> {
        match source {
            templates::TemplateSource::Default => {
                // Built on first use, and rebuilt when the staged vm-agent is
                // newer than the cached image.
                self.rootfs
                    .ensure_default_rootfs(&self.default_rootfs)
                    .await
                    .map_err(|e| SandboxError::Internal(format!("default template: {e}")))?;
                Ok(self.default_rootfs.clone())
            }
            templates::TemplateSource::DockerImage(image) => {
                // Pass the images snapshots depend on so the conversion's
                // cache sweep leaves them alone — a restore has no way to
                // rebuild its copy-on-write origin.
                let pinned = self
                    .manager
                    .pinned_rootfs_paths()
                    .map_err(SandboxError::from)?;
                self.hooks
                    .image_rootfs(image, ImageOrigin::Reference, &self.rootfs, &pinned)
                    .await
                    .map_err(|e| SandboxError::Internal(format!("template {image}: {e:#}")))
            }
            templates::TemplateSource::Catalog(resolved) => {
                let path = &resolved.entry.rootfs_path;
                if !std::path::Path::new(path).is_file() {
                    // Distinguish the caller-visible race — a concurrent
                    // Delete unpinned the rootfs and a build's sweep
                    // reclaimed it — from genuine pin corruption. Neither is
                    // a rebuild trigger.
                    return Err(match self.manager.get_template(&resolved.name) {
                        Err(ComputerError::TemplateNotFound(_)) => {
                            SandboxError::from(ComputerError::TemplateNotFound(format!(
                                "{} (deleted while this create was resolving it)",
                                resolved.name
                            )))
                        }
                        _ => SandboxError::Internal(format!(
                            "template {} rootfs {path} is missing; the catalog pin failed",
                            resolved.name
                        )),
                    });
                }
                Ok(path.clone())
            }
        }
    }

    /// Stop a sandbox.
    pub async fn stop_request(
        &self,
        req: sandbox_v1::StopSandboxRequest,
    ) -> Result<(), SandboxError> {
        self.manager
            .stop_computer(&req.id, req.timeout_seconds)
            .await
            .map_err(SandboxError::from)?;
        self.hooks.deregister_dns(&req.id);
        Ok(())
    }

    /// Pause a sandbox: checkpoint, then release its VM while keeping the
    /// record and disk under the same id (CORE-21). The sandbox's DNS entry
    /// is dropped with its released IP; Resume re-registers the fresh one.
    pub async fn pause_request(
        &self,
        req: sandbox_v1::PauseSandboxRequest,
    ) -> Result<(), SandboxError> {
        self.manager
            .pause_computer(&req.id)
            .await
            .map_err(SandboxError::from)?;
        self.hooks.deregister_dns(&req.id);
        Ok(())
    }

    /// Resume a paused sandbox in place and re-register its fresh IP.
    ///
    /// The wire reason is constrained to the two values the contract
    /// documents; anything else (including empty) reads as an explicit
    /// resume rather than injecting arbitrary event attributes.
    pub async fn resume_request(
        &self,
        req: arcbox_connect::v1::SandboxResumeCommand,
    ) -> Result<arcbox_connect::v1::SandboxResumeResponse, SandboxError> {
        let reason = if req.reason == arcbox_computer_runtime::pause_reason::AUTO_RESUME {
            arcbox_computer_runtime::pause_reason::AUTO_RESUME
        } else {
            arcbox_computer_runtime::pause_reason::RESUME
        };
        let ip_address = self
            .manager
            .resume_computer(&req.id, reason)
            .await
            .map_err(SandboxError::from)?;
        self.register_sandbox_dns(&req.id, &ip_address)?;
        Ok(arcbox_connect::v1::SandboxResumeResponse {
            ip_address,
            ..Default::default()
        })
    }

    /// Replace a sandbox's lifecycle deadlines (CORE-60): TTL re-armed from
    /// now, idle timeout/policy replaced. Absent fields are unchanged; an
    /// explicit `UNSPECIFIED` policy restores the daemon default (KILL).
    pub async fn set_lifecycle_request(
        &self,
        req: sandbox_v1::SetLifecycleRequest,
    ) -> Result<(), SandboxError> {
        let update = arcbox_computer_runtime::LifecycleUpdate {
            ttl_seconds: req.ttl_seconds,
            idle_timeout_seconds: req.idle_timeout_seconds,
            on_idle: req
                .on_idle
                .map(|value| idle_action_to_spec(value.as_known().unwrap_or_default())),
        };
        self.manager
            .set_computer_lifecycle(&req.id, update)
            .await
            .map_err(SandboxError::from)
    }

    /// Remove a sandbox.
    pub async fn remove_request(
        &self,
        req: sandbox_v1::RemoveSandboxRequest,
    ) -> Result<(), SandboxError> {
        self.manager
            .remove_computer(&req.id, req.force)
            .await
            .map_err(SandboxError::from)?;
        self.hooks.deregister_dns(&req.id);
        self.clear_stale_completed_create(&req.id);
        Ok(())
    }

    /// Inspect a sandbox.
    pub fn inspect(&self, payload: &[u8]) -> Result<sandbox_v1::SandboxInfo, SandboxError> {
        let req = sandbox_v1::InspectSandboxRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        let info = self
            .manager
            .inspect_computer(&req.id)
            .map_err(SandboxError::from)?;
        Ok(convert::info_to_proto(info))
    }

    /// List sandboxes (id-ordered, paginated).
    pub fn list(&self, payload: &[u8]) -> Result<sandbox_v1::ListSandboxesResponse, SandboxError> {
        let req = sandbox_v1::ListSandboxesRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        let state_filter = convert::state_filter(req.state.as_known().unwrap_or_default());
        let labels: std::collections::HashMap<String, String> = req.labels.into_iter().collect();
        let summaries = self
            .manager
            .list_computers(state_filter, &labels)
            .map_err(SandboxError::from)?;
        let (page, next_page_token) =
            convert::paginate(summaries, |s| &s.id, req.page_size, &req.page_token);
        Ok(sandbox_v1::ListSandboxesResponse {
            sandboxes: page.into_iter().map(convert::summary_to_proto).collect(),
            next_page_token,
            ..Default::default()
        })
    }

    /// Return the active generation's network identity (external pool IP,
    /// cleanup token, and addressing mode).
    pub fn sandbox_network_identity(
        &self,
        sandbox_id: &str,
    ) -> Result<arcbox_computer_runtime::ComputerNetworkIdentity, SandboxError> {
        self.manager
            .computer_network_identity(sandbox_id)
            .map_err(SandboxError::from)
    }

    pub async fn wait_startup_cleanup_complete(&self) {
        self.manager.wait_startup_cleanup_complete().await;
    }

    /// Return the durable cleanup ticket for a terminal generation, if its
    /// sandbox had networking enabled.
    pub async fn pending_cleanup_ticket(
        &self,
        sandbox_id: &str,
    ) -> Result<Option<arcbox_connect::v1::SandboxCleanupTicket>, SandboxError> {
        Ok(self
            .manager
            .pending_network_cleanups()
            .await
            .map_err(SandboxError::from)?
            .into_iter()
            .find_map(|(id, token)| {
                (id == sandbox_id).then_some(arcbox_connect::v1::SandboxCleanupTicket {
                    id,
                    token,
                    startup: false,
                    ..Default::default()
                })
            }))
    }

    /// Snapshot every durable cleanup generation after startup reconciliation.
    pub async fn pending_cleanup_tickets(
        &self,
    ) -> Result<Vec<arcbox_connect::v1::SandboxCleanupTicket>, SandboxError> {
        let mut tickets = self
            .manager
            .pending_network_cleanups()
            .await
            .map_err(SandboxError::from)?
            .into_iter()
            .map(|(id, token)| arcbox_connect::v1::SandboxCleanupTicket {
                id,
                token,
                startup: false,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        if let Some(token) = self
            .manager
            .startup_cleanup_token()
            .await
            .map_err(SandboxError::from)?
        {
            tickets.push(arcbox_connect::v1::SandboxCleanupTicket {
                id: STARTUP_CLEANUP_ID.into(),
                token,
                startup: true,
                ..Default::default()
            });
        }
        Ok(tickets)
    }

    /// Validate one exact cleanup generation before host-side deletion.
    ///
    /// The address comes back as v4 because that is what the rules it
    /// gates are written in: the System VM's DNAT and fwmark rules are
    /// iptables, not ip6tables. A lease from another dataplane would be
    /// one this cleanup path could not express.
    pub async fn prepare_cleanup(
        &self,
        ticket: &arcbox_connect::v1::SandboxCleanupTicket,
    ) -> Result<std::net::Ipv4Addr, SandboxError> {
        if ticket.startup {
            if ticket.id != STARTUP_CLEANUP_ID {
                return Err(SandboxError::Decode(
                    "invalid sandbox startup cleanup ticket".into(),
                ));
            }
            self.manager
                .validate_startup_cleanup(&ticket.token)
                .await
                .map_err(SandboxError::from)?;
            return Ok(std::net::Ipv4Addr::UNSPECIFIED);
        }
        let lease = self
            .manager
            .validate_network_cleanup(&ticket.id, &ticket.token)
            .await
            .map_err(SandboxError::from)?;
        match lease.ip {
            std::net::IpAddr::V4(ip) => Ok(ip),
            std::net::IpAddr::V6(ip) => Err(SandboxError::Internal(format!(
                "sandbox {} holds {ip}; host cleanup here is IPv4-only",
                ticket.id
            ))),
        }
    }

    /// Revalidate and recycle one exact generation after guest DNAT cleanup.
    pub async fn finalize_cleanup(
        &self,
        ticket: &arcbox_connect::v1::SandboxCleanupTicket,
    ) -> Result<(), SandboxError> {
        if ticket.startup {
            if ticket.id != STARTUP_CLEANUP_ID {
                return Err(SandboxError::Decode(
                    "invalid sandbox startup cleanup ticket".into(),
                ));
            }
            return self
                .manager
                .finalize_startup_cleanup(&ticket.token)
                .await
                .map_err(SandboxError::from);
        }
        self.manager
            .finalize_network_cleanup(&ticket.id, &ticket.token)
            .await
            .map_err(SandboxError::from)?;
        self.hooks.deregister_dns(&ticket.id);
        Ok(())
    }

    fn validate_dns_id(&self, id: &str) -> Result<(), SandboxError> {
        if !id.is_empty() {
            arcbox_dns::claims::ResourceScope::Sandbox
                .name(id, self.hooks.dns_domain())
                .map_err(SandboxError::InvalidArgument)?;
        }
        Ok(())
    }

    fn register_sandbox_dns(&self, id: &str, ip: &str) -> Result<(), SandboxError> {
        self.hooks.register_dns(id, ip).map_err(|error| {
            SandboxError::Internal(format!("register sandbox {id} DNS: {error:#}"))
        })
    }

    pub(crate) fn clear_stale_completed_create(&self, id: &str) {
        self.creates.clear_completed_if(id, || {
            completed_create_is_stale(
                self.manager
                    .inspect_computer(&id.to_owned())
                    .map(|info| info.state),
            )
        });
    }
}

fn completed_create_is_stale(state: Result<ComputerState, ComputerError>) -> bool {
    match state {
        Ok(ComputerState::Stopped | ComputerState::Failed) | Err(ComputerError::NotFound(_)) => {
            true
        }
        // A paused sandbox is logically alive: the same-id create replay
        // must keep answering until it is actually removed.
        Ok(
            ComputerState::Starting
            | ComputerState::Ready
            | ComputerState::Running
            | ComputerState::Stopping
            | ComputerState::Pausing
            | ComputerState::Paused,
        )
        | Err(_) => false,
    }
}

/// Convert a `CreateSandboxRequest` proto to a [`ComputerSpec`].
fn proto_to_spec(req: sandbox_v1::CreateSandboxRequest) -> Result<ComputerSpec, SandboxError> {
    // An unset `limits`/`network` field derefs to the default instance, and
    // an unknown wire value falls back to UNSPECIFIED — the proto3 defaults.
    let (vcpus, memory_mib) = (req.limits.vcpus, req.limits.memory_mib);
    let network = match req.network.as_option() {
        Some(net) => convert::network_spec_from_proto(net)?,
        None => ComputerNetworkSpec {
            mode: "tap".into(),
            ..Default::default()
        },
    };
    Ok(ComputerSpec {
        id: if req.id.is_empty() {
            None
        } else {
            Some(req.id)
        },
        labels: req.labels.into_iter().collect(),
        // Boot recipe fields are resolved from the template, never from the
        // request (CORE-54); the manager fills kernel/boot_args defaults.
        kernel: String::new(),
        rootfs: String::new(),
        boot_args: String::new(),
        vcpus,
        memory_mib,
        cmd: req.cmd,
        env: req.env.into_iter().collect(),
        working_dir: req.working_dir,
        user: req.user,
        mounts: req
            .mounts
            .into_iter()
            .map(|m| ComputerMountSpec {
                source: m.source,
                target: m.target,
                readonly: m.readonly,
            })
            .collect(),
        network,
        ttl_seconds: req.ttl_seconds,
        ssh_public_key: req.ssh_public_key,
        idle_timeout_seconds: req.idle_timeout_seconds,
        on_idle: idle_action_to_spec(req.on_idle.as_known().unwrap_or_default()),
        // Filled by create_once from the resolved catalog entry; a request
        // never names a snapshot or a probe directly (CORE-54).
        template_warm: None,
        ready_probe: None,
    })
}

/// Map the wire idle policy onto the manager's; `UNSPECIFIED` (and unknown
/// future values) resolve to the daemon default, KILL.
fn idle_action_to_spec(action: sandbox_v1::IdleAction) -> arcbox_computer_runtime::IdleAction {
    match action {
        sandbox_v1::IdleAction::Pause => arcbox_computer_runtime::IdleAction::Pause,
        sandbox_v1::IdleAction::Kill | sandbox_v1::IdleAction::Unspecified => {
            arcbox_computer_runtime::IdleAction::Kill
        }
    }
}

fn create_uses_network(request: &sandbox_v1::CreateSandboxRequest) -> bool {
    !matches!(
        request.network.mode.as_known().unwrap_or_default(),
        sandbox_v1::NetworkMode::None
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_networked_create_waits_for_startup_cleanup() {
        assert!(create_uses_network(
            &sandbox_v1::CreateSandboxRequest::default()
        ));
        assert!(!create_uses_network(&sandbox_v1::CreateSandboxRequest {
            network: sandbox_v1::NetworkSpec {
                mode: sandbox_v1::NetworkMode::None.into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }));
    }

    #[test]
    fn completed_create_is_stale_only_after_terminal_or_removed_state() {
        for state in [
            ComputerState::Starting,
            ComputerState::Ready,
            ComputerState::Running,
            ComputerState::Stopping,
        ] {
            assert!(!completed_create_is_stale(Ok(state)));
        }
        for state in [ComputerState::Stopped, ComputerState::Failed] {
            assert!(completed_create_is_stale(Ok(state)));
        }
        assert!(completed_create_is_stale(Err(ComputerError::NotFound(
            "removed".into()
        ))));
        assert!(!completed_create_is_stale(Err(ComputerError::Config(
            "inspect failed".into()
        ))));
    }
}

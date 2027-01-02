//! Inject the current public CA before a container starts, without executing image code.

mod archive;
mod bundle;
mod cache;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use cache::CaInjectionCache;

use super::{guest::Container, lifecycle::Lifecycle};
use cache::CaCacheEntry;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use arcbox_connect::v1::InjectContainerCaRequest;
use arcbox_engine::{EngineError, agent_client::AgentClient};
use arcbox_error::CommonError;
use arcbox_local_ca::PublicAuthority;
use axum::{
    body::{Body, to_bytes},
    http::{StatusCode, header},
    response::Response,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{
    api::AppState,
    error::{DockerError, Result},
    proxy::ActivityClass,
};

const OPT_OUT: &str = "dev.arcbox.add-ca-certificates";
const BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/var/lib/ca-certificates/ca-bundle.pem",
    "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
    "/etc/ssl/cert.pem",
];
const UNAVAILABLE: &str =
    "ArcBox CA injection is pending: the current, valid public CA is not published.";
const MAX_CONTAINER_START_BODY_BYTES: usize = 1024 * 1024;

#[cfg(test)]
type AgentConnectorFn = dyn Fn() -> Result<Option<AgentClient>> + Send + Sync;

#[cfg(test)]
#[derive(Clone)]
enum ActiveRootOverride {
    Pem(Vec<u8>),
    Missing,
}

/// Test-only overrides for active CA root loading and guest-agent wiring.
#[cfg(test)]
#[derive(Default)]
pub struct CaTestHooks {
    active_root: std::sync::Mutex<Option<ActiveRootOverride>>,
    agent_connector: std::sync::Mutex<Option<std::sync::Arc<AgentConnectorFn>>>,
}

#[cfg(test)]
impl CaTestHooks {
    pub(crate) fn set_active_root(&self, pem: Option<Vec<u8>>) {
        let state = pem.map_or(ActiveRootOverride::Missing, ActiveRootOverride::Pem);
        *self.active_root.lock().unwrap() = Some(state);
    }

    pub(crate) fn set_agent_connector<F>(&self, connector: F)
    where
        F: Fn() -> Result<Option<AgentClient>> + Send + Sync + 'static,
    {
        *self.agent_connector.lock().unwrap() = Some(std::sync::Arc::new(connector));
    }

    fn active_root(&self) -> Option<ActiveRootOverride> {
        self.active_root.lock().unwrap().clone()
    }

    fn connect_agent(&self) -> Option<Result<Option<AgentClient>>> {
        let connector = self.agent_connector.lock().unwrap().clone()?;
        Some(connector())
    }
}

struct ActiveCa {
    pem: Vec<u8>,
    fingerprint: String,
}

impl ActiveCa {
    fn from_pem(pem: Vec<u8>) -> Result<Self> {
        let authority = PublicAuthority::from_pem(&pem)
            .map_err(|e| DockerError::Server(format!("invalid published ArcBox CA: {e}")))?;
        let fingerprint = hex::encode(Sha256::digest(authority.der()));
        Ok(Self { pem, fingerprint })
    }
}

pub(super) async fn after_create(state: &AppState, response: Response) -> Result<Response> {
    if response.status() != StatusCode::CREATED || !state.runtime.config().tls.enabled {
        return Ok(response);
    }
    let (mut parts, body) = response.into_parts();
    let bytes = to_bytes(body, 1024 * 1024).await.map_err(|e| {
        DockerError::GuestUnavailable(format!("failed to read container creation: {e}"))
    })?;
    let mut value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| DockerError::Server(format!("invalid container creation response: {e}")))?;
    let id = value["Id"]
        .as_str()
        .ok_or_else(|| DockerError::Server("container creation response has no ID".into()))?;
    let result = async {
        let start = Lifecycle::acquire(state, id).await?;
        reconcile_with_inspect(state, &start.id, &start.inspect).await
    }
    .await;
    let warnings = match result {
        Ok(warnings) => warnings,
        Err(error) => vec![format!(
            "ArcBox CA injection failed; container start will retry: {error}"
        )],
    };
    if warnings.is_empty() {
        return Ok(Response::from_parts(parts, Body::from(bytes)));
    }
    if value["Warnings"].is_null() {
        value["Warnings"] = serde_json::json!([]);
    }
    let target = value["Warnings"]
        .as_array_mut()
        .ok_or_else(|| DockerError::Server("invalid container creation warnings".into()))?;
    target.extend(warnings.into_iter().map(serde_json::Value::String));
    parts.headers.remove(header::CONTENT_LENGTH);
    Ok(Response::from_parts(parts, Body::from(value.to_string())))
}

pub(super) fn report_warnings(response: &mut Response, warnings: Vec<String>) {
    for warning in warnings {
        tracing::warn!(%warning, "container CA injection incomplete");
        // These messages contain only static ASCII text and fixed bundle paths.
        response.headers_mut().append(
            header::WARNING,
            format!("299 ArcBox \"{warning}\"")
                .parse()
                .expect("CA warnings are valid header text"),
        );
    }
}

/// Proxies a start or restart, retrying while the overlay of the last archive request is busy.
pub(super) async fn proxy_start(
    state: &AppState,
    uri: &axum::http::Uri,
    request: axum::http::Request<Body>,
) -> Result<Response> {
    let (parts, body) = request.into_parts();
    let body = crate::error::read_bounded_body(body, MAX_CONTAINER_START_BODY_BYTES).await?;
    let mut delay = archive::BUSY_RETRY_DELAY;
    for attempt in 0..=archive::BUSY_RETRIES {
        // `Parts` is not `Clone` (its extensions are not); a start carries none.
        let mut request = axum::http::Request::new(Body::from(body.clone()));
        *request.method_mut() = parts.method.clone();
        *request.uri_mut() = parts.uri.clone();
        *request.version_mut() = parts.version;
        *request.headers_mut() = parts.headers.clone();
        let response = super::super::proxy_to_system_vm(state, uri, request).await?;
        if response.status() != StatusCode::INTERNAL_SERVER_ERROR
            || attempt == archive::BUSY_RETRIES
        {
            return Ok(response);
        }
        let (response_parts, response_body) = response.into_parts();
        let error = to_bytes(response_body, 1024 * 1024).await.map_err(|e| {
            DockerError::GuestUnavailable(format!("failed to read container start error: {e}"))
        })?;
        if !String::from_utf8_lossy(&error).contains("device or resource busy") {
            return Ok(Response::from_parts(response_parts, Body::from(error)));
        }
        tokio::time::sleep(delay).await;
        delay *= 2;
    }
    unreachable!("the last attempt returns its response")
}

/// Reconciles CA trust bundles before `start_container`, skipping guest I/O
/// when the container opted out or when `after_create` injected the currently
/// active CA fingerprint.
///
/// The create-time `Injected` entry covers only create -> first start: once
/// container code has run it may rewrite its bundles (`update-ca-certificates`),
/// so every later start reconciles again, matching `restart`.
pub(super) async fn reconcile_for_start(
    state: &AppState,
    id: &str,
    inspect: &[u8],
) -> Result<Vec<String>> {
    if !state.runtime.config().tls.enabled {
        return Ok(Vec::new());
    }
    let result = reconcile_for_start_inner(state, id, inspect).await;
    state.ca_cache.forget_injected(id);
    result
}

/// Reconciles before `restart_container`; never leaves an `Injected` entry
/// behind for a later start to skip on.
pub(super) async fn reconcile_for_restart(
    state: &AppState,
    id: &str,
    inspect: &[u8],
) -> Result<Vec<String>> {
    let result = reconcile_with_inspect(state, id, inspect).await;
    state.ca_cache.forget_injected(id);
    result
}

async fn reconcile_for_start_inner(
    state: &AppState,
    id: &str,
    inspect: &[u8],
) -> Result<Vec<String>> {
    let generation = state.runtime.system_vm_restart_generation();
    match state.ca_cache.lookup(generation, id) {
        Some(CaCacheEntry::OptedOut) => Ok(Vec::new()),
        Some(CaCacheEntry::Injected {
            fingerprint,
            warnings,
        }) => {
            let metadata: Metadata = serde_json::from_slice(inspect).map_err(|e| {
                DockerError::Server(format!("invalid container inspect response: {e}"))
            })?;
            if metadata.disabled() {
                state.ca_cache.record_opted_out(generation, id);
                return Ok(Vec::new());
            }
            if let Some(reason) = metadata.unsupported() {
                return Ok(vec![reason.into()]);
            }
            let loader = active_root_loader(state).await;
            let active = load_validated_active_ca(loader).await?;
            if let Some(active) = active {
                if active.fingerprint == fingerprint {
                    return Ok(warnings);
                }
                let _lease = state.proxy.activity_lease();
                let result =
                    reconcile_active_ca(state, id, id, &metadata, generation, active).await;
                crate::proxy::invalidate_on_guest_error(state, result)
            } else {
                Ok(vec![UNAVAILABLE.into()])
            }
        }
        None => reconcile_with_inspect(state, id, inspect).await,
    }
}

pub(super) async fn reconcile_with_inspect(
    state: &AppState,
    id: &str,
    inspect: &[u8],
) -> Result<Vec<String>> {
    if !state.runtime.config().tls.enabled {
        return Ok(Vec::new());
    }
    let loader = active_root_loader(state).await;
    let result = reconcile_inner(state, id, Some(inspect), loader).await;
    crate::proxy::invalidate_on_guest_error(state, result)
}

#[cfg(test)]
pub(super) async fn reconcile(state: &AppState, id: &str) -> Result<Vec<String>> {
    if !state.runtime.config().tls.enabled {
        return Ok(Vec::new());
    }
    let loader = active_root_loader(state).await;
    let result = reconcile_inner(state, id, None, loader).await;
    crate::proxy::invalidate_on_guest_error(state, result)
}

async fn active_root_loader(
    state: &AppState,
) -> impl FnOnce() -> Result<Option<Vec<u8>>> + Send + 'static {
    #[cfg(test)]
    let root_override = state.ca_test_hooks.active_root();
    let tls_dir = state.runtime.config().data_dir.join("tls");
    let published = tokio::fs::read(tls_dir.join("ca.pem")).await;
    move || {
        #[cfg(test)]
        if let Some(overridden) = root_override {
            return Ok(match overridden {
                ActiveRootOverride::Pem(pem) => Some(pem),
                ActiveRootOverride::Missing => None,
            });
        }
        match published {
            Ok(pem) => published_root(&tls_dir, pem),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
async fn reconcile_with_root<F>(state: &AppState, id: &str, root: F) -> Result<Vec<String>>
where
    F: FnOnce() -> Result<Option<Vec<u8>>> + Send + 'static,
{
    reconcile_inner(state, id, None, root).await
}

async fn reconcile_inner<F>(
    state: &AppState,
    id: &str,
    preloaded_inspect: Option<&[u8]>,
    root: F,
) -> Result<Vec<String>>
where
    F: FnOnce() -> Result<Option<Vec<u8>>> + Send + 'static,
{
    super::super::ensure_system_vm_ready(state, ActivityClass::Active).await?;
    let _lease = state.proxy.activity_lease();
    let fetched;
    let inspect_bytes = if let Some(bytes) = preloaded_inspect {
        bytes
    } else {
        fetched = Container { state, id }.inspect().await?;
        &fetched
    };
    let metadata: Metadata = serde_json::from_slice(inspect_bytes)
        .map_err(|e| DockerError::Server(format!("invalid container inspect response: {e}")))?;
    let canonical_id = if metadata.id.is_empty() {
        id
    } else {
        metadata.id.as_str()
    };
    let generation = state.runtime.system_vm_restart_generation();
    if metadata.disabled() {
        state.ca_cache.record_opted_out(generation, canonical_id);
        return Ok(Vec::new());
    }
    if let Some(reason) = metadata.unsupported() {
        return Ok(vec![reason.into()]);
    }
    let Some(active) = load_validated_active_ca(root).await? else {
        return Ok(vec![UNAVAILABLE.into()]);
    };
    reconcile_active_ca(state, id, canonical_id, &metadata, generation, active).await
}

async fn load_validated_active_ca<F>(root: F) -> Result<Option<ActiveCa>>
where
    F: FnOnce() -> Result<Option<Vec<u8>>> + Send + 'static,
{
    let pem = tokio::task::spawn_blocking(root)
        .await
        .map_err(|e| DockerError::Server(format!("failed to inspect public CA: {e}")))??;
    pem.map(ActiveCa::from_pem).transpose()
}

async fn reconcile_active_ca(
    state: &AppState,
    request_id: &str,
    canonical_id: &str,
    metadata: &Metadata,
    generation: u64,
    active: ActiveCa,
) -> Result<Vec<String>> {
    if let Some(agent) = connect_system_agent_if_wired(state).await? {
        let ca_pem = String::from_utf8(active.pem)
            .map_err(|e| DockerError::Server(format!("invalid published ArcBox CA UTF-8: {e}")))?;
        let cancelled = CancellationToken::new();
        let response = agent
            .inject_container_ca(
                InjectContainerCaRequest {
                    container_id: canonical_id.to_owned(),
                    ca_pem,
                    ca_fingerprint: active.fingerprint.clone(),
                    ..Default::default()
                },
                &cancelled,
            )
            .await
            .map_err(map_agent_ca_error)?;
        if response.injected {
            let applied = if response.applied_fingerprint.is_empty() {
                active.fingerprint
            } else {
                response.applied_fingerprint
            };
            state.ca_cache.record_injected(
                generation,
                canonical_id,
                applied,
                response.warnings.clone(),
            );
        }
        return Ok(response.warnings);
    }

    let container = Container {
        state,
        id: request_id,
    };
    for mount in &metadata.mounts {
        if !container
            .has_no_symlink(Path::new(&mount.destination))
            .await?
        {
            return Ok(vec![
                "ArcBox CA injection skipped: a container mount has an unresolved or symbolic path."
                    .into(),
            ]);
        }
    }
    let mut updated = 0;
    let mut warnings = Vec::new();
    for path in BUNDLES {
        if metadata.mounted(Path::new(path)) {
            warnings.push(format!(
                "ArcBox CA injection skipped caller-mounted bundle {path}."
            ));
            continue;
        }
        if container.has_no_symlink(Path::new(path)).await? {
            container.reconcile_bundle(path, &active.pem).await?;
            updated += 1;
        }
    }
    if updated == 0 {
        warnings.push(
            "ArcBox CA injection skipped: no supported regular PEM system bundle was found.".into(),
        );
    } else {
        state.ca_cache.record_injected(
            generation,
            canonical_id,
            active.fingerprint,
            warnings.clone(),
        );
    }
    Ok(warnings)
}

async fn connect_system_agent_if_wired(state: &AppState) -> Result<Option<AgentClient>> {
    #[cfg(test)]
    if let Some(result) = state.ca_test_hooks.connect_agent() {
        return result;
    }
    match state.runtime.connect_system_agent().await {
        Ok(agent) => Ok(Some(agent)),
        // Offline `skip_vm_check` test runtimes have no hypervisor VM registered
        // for `"default"`, so fall back to the HTTP `/archive` adapter path.
        Err(arcbox_core::CoreError::Common(CommonError::NotFound(_))) => Ok(None),
        Err(err) => Err(DockerError::GuestUnavailable(format!(
            "failed to connect system agent for container CA injection: {err}"
        ))),
    }
}

fn map_agent_ca_error(err: EngineError) -> DockerError {
    match err {
        EngineError::Transport { .. }
        | EngineError::Common(CommonError::Timeout(_) | CommonError::Io(_)) => {
            DockerError::GuestUnavailable(format!(
                "guest agent CA injection transport error: {err}"
            ))
        }
        other => DockerError::Server(format!("guest agent CA injection failed: {other}")),
    }
}

#[cfg(target_os = "macos")]
fn published_root(tls_dir: &Path, pem: Vec<u8>) -> Result<Option<Vec<u8>>> {
    let authority = PublicAuthority::from_pem(&pem)
        .map_err(|e| DockerError::Server(format!("invalid published ArcBox CA: {e}")))?;
    let current = arcbox_local_ca::KeychainAuthority::existing_certificate(tls_dir)
        .map_err(|e| DockerError::Server(format!("failed to inspect current ArcBox CA: {e}")))?;
    Ok((current.as_deref() == Some(authority.der())
        && authority
            .validity()
            .is_valid_at(std::time::SystemTime::now().into()))
    .then_some(pem))
}

#[cfg(not(target_os = "macos"))]
fn published_root(_tls_dir: &Path, _pem: Vec<u8>) -> Result<Option<Vec<u8>>> {
    Ok(None)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Metadata {
    #[serde(default)]
    id: String,
    config: Config,
    host_config: HostConfig,
    state: State,
    mounts: Vec<Mount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Config {
    labels: Option<HashMap<String, String>>,
    env: Option<Vec<String>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HostConfig {
    readonly_rootfs: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct State {
    running: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    destination: PathBuf,
}

impl Metadata {
    fn disabled(&self) -> bool {
        self.config
            .labels
            .as_ref()
            .and_then(|labels| labels.get(OPT_OUT))
            .is_some_and(|value| value == "false")
    }
    fn unsupported(&self) -> Option<&'static str> {
        if self.state.running {
            return Some("ArcBox CA injection skipped: the container is already running.");
        }
        if self.host_config.readonly_rootfs {
            return Some("ArcBox CA injection skipped: the container rootfs is read-only.");
        }
        if self.config.env.iter().flatten().any(|value| {
            value.split_once('=').is_some_and(|(name, _)| {
                matches!(
                    name,
                    "SSL_CERT_FILE"
                        | "SSL_CERT_DIR"
                        | "CURL_CA_BUNDLE"
                        | "REQUESTS_CA_BUNDLE"
                        | "NODE_EXTRA_CA_CERTS"
                        | "JAVA_TOOL_OPTIONS"
                        | "_JAVA_OPTIONS"
                )
            })
        }) {
            return Some(
                "ArcBox CA injection skipped: the container configures a custom certificate environment.",
            );
        }
        None
    }
    fn mounted(&self, path: &Path) -> bool {
        self.mounts
            .iter()
            .any(|mount| path.starts_with(&mount.destination))
    }
}

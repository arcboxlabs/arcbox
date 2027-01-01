//! Guest-local single-shot container CA bundle reconciliation (P-01).
//!
//! Replaces multi-round host `/archive` tar uploads by inspecting container
//! metadata over `/var/run/docker.sock` and updating the 5 standard PEM trust
//! bundles directly inside the container's OverlayFS `upper_dir` in one pass.

#[cfg(target_os = "linux")]
mod linux;
pub mod overlay;
#[cfg(test)]
mod tests;

#[cfg(target_os = "linux")]
pub use linux::{inject, remove_marker};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use arcbox_connect::v1::InjectContainerCaResponse;
use arcbox_local_ca::{PublicAuthority, reconcile_trust_bundle};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use overlay::{
    OverlayEntry, lookup_in_overlay, materialize_upper_parents, split_container_path,
    write_upper_bundle_atomic,
};

pub const OPT_OUT_LABEL: &str = "dev.arcbox.add-ca-certificates";
const MAX_BUNDLE_BYTES: u64 = 16 * 1024 * 1024;

pub const UNAVAILABLE_WARNING: &str =
    "ArcBox CA injection is pending: the current, valid public CA is not published.";

pub const STANDARD_BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/var/lib/ca-certificates/ca-bundle.pem",
    "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerInspect {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub config: InspectConfig,
    #[serde(default)]
    pub host_config: InspectHostConfig,
    #[serde(default)]
    pub state: InspectState,
    #[serde(default)]
    pub mounts: Vec<InspectMount>,
    #[serde(default)]
    pub graph_driver: Option<InspectGraphDriver>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InspectConfig {
    pub labels: Option<HashMap<String, String>>,
    pub env: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InspectHostConfig {
    #[serde(default)]
    pub readonly_rootfs: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InspectState {
    #[serde(default)]
    pub running: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InspectMount {
    pub destination: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InspectGraphDriver {
    #[serde(default)]
    pub data: HashMap<String, String>,
}

impl ContainerInspect {
    #[must_use]
    pub fn is_opted_out(&self) -> bool {
        self.config
            .labels
            .as_ref()
            .and_then(|l| l.get(OPT_OUT_LABEL))
            .is_some_and(|v| v == "false")
    }

    #[must_use]
    pub fn unsupported_reason(&self) -> Option<&'static str> {
        if self.state.running {
            return Some("ArcBox CA injection skipped: the container is already running.");
        }
        if self.host_config.readonly_rootfs {
            return Some("ArcBox CA injection skipped: the container rootfs is read-only.");
        }
        if self.config.env.iter().flatten().any(|entry| {
            entry.split_once('=').is_some_and(|(name, _)| {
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

    #[must_use]
    pub fn is_mounted(&self, path: &Path) -> bool {
        self.mounts
            .iter()
            .any(|m| !m.destination.as_os_str().is_empty() && path.starts_with(&m.destination))
    }

    #[must_use]
    pub fn graph_driver_overlay_dirs(&self) -> Option<(PathBuf, Vec<PathBuf>)> {
        let data = &self.graph_driver.as_ref()?.data;
        let upper = data.get("UpperDir").filter(|s| !s.is_empty())?;
        let lowers = data
            .get("LowerDir")
            .map(|s| {
                s.split(':')
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        Some((PathBuf::from(upper), lowers))
    }
}

#[must_use]
pub fn effective_fingerprint(provided: &str, authority: &PublicAuthority) -> String {
    let trimmed = provided.trim();
    if !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_'))
    {
        return trimmed.to_owned();
    }
    let digest = Sha256::digest(authority.der());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Decision produced by [`evaluate_preflight`] after inspecting container metadata.
pub enum PreflightDecision {
    /// Return immediately without resolving or mutating OverlayFS layers.
    Skip(InjectContainerCaResponse),
    /// Proceed to reconcile OverlayFS trust bundles with the validated CA.
    Proceed {
        authority: Box<PublicAuthority>,
        fingerprint: String,
    },
}

/// Evaluates container opt-out and unsupported-state checks *before* validating
/// `ca_pem`, matching host `arcbox-docker` CA injection precedence.
pub fn evaluate_preflight(
    inspect: &ContainerInspect,
    ca_pem: &str,
    ca_fingerprint: &str,
    cached_fingerprint: Option<&str>,
) -> Result<PreflightDecision, String> {
    if inspect.is_opted_out() {
        return Ok(PreflightDecision::Skip(InjectContainerCaResponse::default()));
    }
    if let Some(reason) = inspect.unsupported_reason() {
        return Ok(PreflightDecision::Skip(InjectContainerCaResponse {
            injected: false,
            warnings: vec![reason.to_owned()],
            ..Default::default()
        }));
    }
    if ca_pem.trim().is_empty() {
        return Ok(PreflightDecision::Skip(InjectContainerCaResponse {
            injected: false,
            warnings: vec![UNAVAILABLE_WARNING.to_owned()],
            ..Default::default()
        }));
    }
    let authority = PublicAuthority::from_pem(ca_pem.as_bytes())
        .map_err(|err| format!("invalid CA PEM: {err}"))?;
    let fingerprint = effective_fingerprint(ca_fingerprint, &authority);
    if cached_fingerprint.is_some_and(|cached| cached.trim() == fingerprint) {
        return Ok(PreflightDecision::Skip(InjectContainerCaResponse {
            injected: true,
            applied_fingerprint: fingerprint,
            ..Default::default()
        }));
    }
    Ok(PreflightDecision::Proceed {
        authority: Box::new(authority),
        fingerprint,
    })
}

/// Reconciles the 5 standard CA trust bundles across `(upper_dir, lower_dirs)`.
pub fn reconcile_container_layers(
    container_id: &str,
    inspect: &ContainerInspect,
    upper_dir: &Path,
    lower_dirs: &[PathBuf],
    authority: &PublicAuthority,
    fingerprint: &str,
    marker_dir: &Path,
) -> anyhow::Result<InjectContainerCaResponse> {
    if inspect.is_opted_out() {
        return Ok(InjectContainerCaResponse::default());
    }
    if let Some(reason) = inspect.unsupported_reason() {
        return Ok(InjectContainerCaResponse {
            injected: false,
            warnings: vec![reason.to_owned()],
            ..Default::default()
        });
    }
    let marker_path = marker_dir.join(container_id);
    if fs::read_to_string(&marker_path).is_ok_and(|cached| cached.trim() == fingerprint) {
        return Ok(InjectContainerCaResponse {
            injected: true,
            applied_fingerprint: fingerprint.to_owned(),
            ..Default::default()
        });
    }

    let mut layers = Vec::with_capacity(1 + lower_dirs.len());
    layers.push(upper_dir);
    layers.extend(lower_dirs.iter().map(PathBuf::as_path));

    for mount in &inspect.mounts {
        if matches!(
            lookup_in_overlay(&layers, &mount.destination),
            OverlayEntry::Symlink
        ) {
            return Ok(InjectContainerCaResponse {
                injected: false,
                warnings: vec![
                    "ArcBox CA injection skipped: a container mount has an unresolved or symbolic path.".to_owned(),
                ],
                ..Default::default()
            });
        }
    }

    let mut matched = 0usize;
    let mut warnings = Vec::new();
    for bundle_str in STANDARD_BUNDLES {
        let bundle_path = Path::new(bundle_str);
        if inspect.is_mounted(bundle_path) {
            warnings.push(format!(
                "ArcBox CA injection skipped caller-mounted bundle {bundle_str}."
            ));
            continue;
        }
        let OverlayEntry::RegularFile {
            path,
            uid,
            gid,
            mode,
            size,
        } = lookup_in_overlay(&layers, bundle_path)
        else {
            continue;
        };
        if size > MAX_BUNDLE_BYTES {
            warnings.push(format!(
                "ArcBox CA injection skipped oversized trust bundle {bundle_str}."
            ));
            continue;
        }
        let existing = fs::read(&path)?;
        let replacement = match reconcile_trust_bundle(&existing, Some(authority)) {
            Ok(bytes) => bytes,
            Err(err) => {
                warnings.push(format!(
                    "ArcBox CA injection skipped invalid trust bundle {bundle_str}: {err}"
                ));
                continue;
            }
        };
        matched += 1;
        if replacement != existing {
            let parts = split_container_path(bundle_path).expect("static bundle path is valid");
            let upper_parent = materialize_upper_parents(&layers, upper_dir, &parts)?;
            let file_name = parts.last().expect("static bundle path has file name");
            write_upper_bundle_atomic(&upper_parent, file_name, &replacement, uid, gid, mode)?;
        }
    }

    if matched == 0 {
        warnings.push(
            "ArcBox CA injection skipped: no supported regular PEM system bundle was found."
                .to_owned(),
        );
        return Ok(InjectContainerCaResponse {
            injected: false,
            warnings,
            ..Default::default()
        });
    }

    if fs::create_dir_all(marker_dir).is_ok() {
        let _ = fs::write(&marker_path, format!("{fingerprint}\n"));
    }
    Ok(InjectContainerCaResponse {
        injected: true,
        warnings,
        applied_fingerprint: fingerprint.to_owned(),
        ..Default::default()
    })
}

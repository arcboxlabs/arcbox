//! Guest-local single-shot container CA bundle reconciliation (P-01).
//!
//! Replaces multi-round host `/archive` tar uploads by inspecting container
//! metadata over `/var/run/docker.sock` and updating the 5 standard PEM trust
//! bundles directly inside the container's OverlayFS `upper_dir` in one pass.

pub mod overlay;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use arcbox_local_ca::PublicAuthority;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

pub const OPT_OUT_LABEL: &str = "dev.arcbox.add-ca-certificates";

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

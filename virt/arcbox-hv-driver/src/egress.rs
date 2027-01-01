//! Serializable outbound egress policy threaded between [`crate::HvDriver`]
//! and each `arcbox-hv-vmm` sandbox process (`V-05`).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Outbound isolation policy for an `arcbox-hv-vmm` guest datapath.
///
/// Mirrors `arcbox_proxy::EgressPolicy` on the control wire without adding
/// extra crate edges to the `arcbox-hv-driver` package. Defaults to
/// [`Self::SandboxRestricted`] (host, local-network, and non-global-unicast
/// destinations blocked) because `arcbox-hv-vmm` hosts isolated sandboxes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EgressPolicy {
    /// System VM & Distro Machine policy: rewrites `gateway_ip` -> `127.0.0.1`
    /// and allows LAN access while blocking direct `127/8`, `0/8`, `::1`, `::`.
    Permissive,
    /// AI Sandbox default: allows global unicast Internet + virtual gateway
    /// DHCP/DNS, blocks `gateway_ip` and non-global-unicast ranges unless
    /// explicitly permitted.
    SandboxRestricted {
        #[serde(default)]
        allow_host: bool,
        #[serde(default)]
        allow_host_ports: BTreeSet<u16>,
        #[serde(default)]
        allow_local_network: bool,
    },
    /// Complete outbound egress disable (`--network none`).
    Disabled,
}

impl Default for EgressPolicy {
    fn default() -> Self {
        Self::sandbox_restricted()
    }
}

impl EgressPolicy {
    /// Default locked-down [`Self::SandboxRestricted`] policy.
    #[must_use]
    pub const fn sandbox_restricted() -> Self {
        Self::SandboxRestricted {
            allow_host: false,
            allow_host_ports: BTreeSet::new(),
            allow_local_network: false,
        }
    }

    /// Permissive policy (`gateway_ip` -> `127.0.0.1` + LAN allowed).
    #[must_use]
    pub const fn permissive() -> Self {
        Self::Permissive
    }

    /// Complete outbound network disable (`--network none`).
    #[must_use]
    pub const fn disabled() -> Self {
        Self::Disabled
    }

    /// Sets `allow_host` when `self` is [`Self::SandboxRestricted`].
    #[must_use]
    pub fn with_allow_host(mut self, allow: bool) -> Self {
        if let Self::SandboxRestricted { allow_host, .. } = &mut self {
            *allow_host = allow;
        }
        self
    }

    /// Sets `allow_host_ports` when `self` is [`Self::SandboxRestricted`].
    #[must_use]
    pub fn with_allow_host_ports(mut self, ports: impl IntoIterator<Item = u16>) -> Self {
        if let Self::SandboxRestricted {
            allow_host_ports: dst,
            ..
        } = &mut self
        {
            *dst = ports.into_iter().collect();
        }
        self
    }

    /// Sets `allow_local_network` when `self` is [`Self::SandboxRestricted`].
    #[must_use]
    pub fn with_allow_local_network(mut self, allow: bool) -> Self {
        if let Self::SandboxRestricted {
            allow_local_network: dst,
            ..
        } = &mut self
        {
            *dst = allow;
        }
        self
    }

    /// Whether outbound network access is completely disabled.
    #[inline]
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Parses a CLI `--egress-policy` argument (shorthand preset or JSON).
    pub fn parse_cli(value: &str) -> Result<Self, String> {
        match value.trim() {
            "sandbox_restricted" | "sandbox-restricted" => Ok(Self::sandbox_restricted()),
            "permissive" => Ok(Self::Permissive),
            "disabled" | "none" => Ok(Self::Disabled),
            json => serde_json::from_str(json)
                .map_err(|e| format!("invalid --egress-policy {value:?}: {e}")),
        }
    }

    /// Encodes this policy as JSON for the `--egress-policy` CLI flag.
    pub fn to_cli_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

impl From<&EgressPolicy> for arcbox_vmm::hv_driver::EgressPolicy {
    fn from(policy: &EgressPolicy) -> Self {
        match policy {
            EgressPolicy::Permissive => Self::Permissive,
            EgressPolicy::SandboxRestricted {
                allow_host,
                allow_host_ports,
                allow_local_network,
            } => Self::SandboxRestricted {
                allow_host: *allow_host,
                allow_host_ports: allow_host_ports.clone(),
                allow_local_network: *allow_local_network,
            },
            EgressPolicy::Disabled => Self::Disabled,
        }
    }
}

impl From<EgressPolicy> for arcbox_vmm::hv_driver::EgressPolicy {
    fn from(policy: EgressPolicy) -> Self {
        Self::from(&policy)
    }
}

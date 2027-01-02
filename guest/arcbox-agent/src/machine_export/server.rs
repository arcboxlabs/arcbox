//! Direct bridge-NIC NFSv3 listener for a distro machine's root export.
//!
//! `nfs3_server` performs no RPC-level authentication of its own. Binding
//! `127.0.0.1` would let any unprivileged local account inside the distro VM
//! mount the root export and overwrite `/etc/shadow`, while binding the bridge
//! NIC without netfilter rules would expose it to sibling VMs on `vmnet`.
//!
//! The listener therefore binds `<bridge_ip>:0` directly and installs top-of-
//! `INPUT` `iptables` rules (`firewall`) admitting only the host's bridge IPv4
//! peer(s) on `<bridge_if>` and dropping every other local or remote packet to
//! that port before accepting connections.

use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use nfs3_server::tcp::{NFSTcp as _, NFSTcpListener};

use super::ExportConfig;
use super::firewall::{ExportFirewallGuard, MACHINE_IPTABLES, host_ipv4_peers};
use super::vfs::MachineRoot;

static ACTIVE_FIREWALL: OnceLock<Arc<ExportFirewallGuard>> = OnceLock::new();

/// Where the host mounts the export from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub address: Ipv4Addr,
    pub port: u16,
}

/// Starts serving `root` directly on `bridge:0` and restricts `INPUT` on
/// `bridge_if` + `port` to the host's IPv4 addresses in `config`.
pub async fn serve(
    root: PathBuf,
    bridge_if: &str,
    bridge: Ipv4Addr,
    config: ExportConfig,
) -> io::Result<Endpoint> {
    let host_peers = host_ipv4_peers(&config.client_addresses)?;
    let fs = MachineRoot::new(root, config.ids);
    let nfs = NFSTcpListener::bind(&format!("{bridge}:0"), fs.clone()).await?;
    let port = nfs.get_listen_port();

    // Install INPUT rules before spawning accept/retire tasks; if firewall
    // setup fails, `nfs` drops immediately without serving a single request.
    let guard = Arc::new(ExportFirewallGuard::install(
        MACHINE_IPTABLES,
        bridge_if,
        bridge,
        port,
        &host_peers,
    )?);
    let _ = ACTIVE_FIREWALL.set(Arc::clone(&guard));

    tokio::spawn(fs.retire_sidecars_forever());
    tokio::spawn(async move {
        let _firewall = guard;
        if let Err(e) = nfs.handle_forever().await {
            tracing::error!(error = %e, "machine export: NFS server stopped accepting");
        }
    });

    tracing::info!(
        interface = bridge_if,
        %bridge,
        port,
        peers = ?host_peers,
        "machine export listening directly on bridge NIC with host-only INPUT firewall"
    );
    Ok(Endpoint {
        address: bridge,
        port,
    })
}

/// Remove the active export's `INPUT` firewall rules during graceful shutdown.
pub fn cleanup_firewall() {
    if let Some(guard) = ACTIVE_FIREWALL.get() {
        guard.remove_now();
    }
}

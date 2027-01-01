//! The guest's primary NAT network, as both macOS VMMs build it.
//!
//! The VMM owns the socketpair and its VMM-side end; this module builds
//! everything behind the host end: DHCP, the DNS forwarder, host egress,
//! the egress proxy, and the inbound listener manager for port forwarding.

use std::net::Ipv4Addr;
use std::os::fd::OwnedFd;
use std::sync::Arc;

pub use arcbox_proxy::EgressPolicy;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::datapath_loop::NetworkDatapath;
use super::egress::HostEgress;
use super::inbound_relay::InboundListenerManager;
use super::proxy_detect::ProxyEnvironment;
use crate::dhcp::{DhcpConfig, DhcpServer};
use crate::dns::{DnsConfig, DnsForwarder, SharedDns};

/// The gateway address the guest sees.
pub const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 1);
/// The address DHCP leases to the guest.
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// The gateway's MAC address.
pub const GATEWAY_MAC: [u8; 6] = [0x02, 0xAB, 0xCD, 0x00, 0x00, 0x01];
const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const POOL_END: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 254);

/// Outbound isolation policy and packet-pool sizing options for [`GuestNat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestNatOptions {
    /// Outbound egress policy enforced across TCP, UDP, ICMP, and gateway DNS.
    pub egress_policy: EgressPolicy,
    /// When `true`, sizes [`FrameClassifier`](super::classifier::FrameClassifier)
    /// using the compact Sandbox pool preset (`256` × `2 KiB` + `32` × `64 KiB`).
    pub compact_pool: bool,
}

impl Default for GuestNatOptions {
    fn default() -> Self {
        Self {
            egress_policy: EgressPolicy::Permissive,
            compact_pool: false,
        }
    }
}

impl GuestNatOptions {
    /// Locked-down Host Sandbox default (`SandboxRestricted` + `compact_pool: true`).
    #[must_use]
    pub fn sandbox_default() -> Self {
        Self {
            egress_policy: EgressPolicy::sandbox_restricted(),
            compact_pool: true,
        }
    }
}

/// A built, not yet running, guest NAT datapath.
pub struct GuestNat {
    /// The datapath. The caller attaches any VMM-specific sinks, then
    /// spawns [`NetworkDatapath::run`].
    pub datapath: NetworkDatapath,
    /// Port forwarding into the guest, fed through the datapath.
    pub inbound: InboundListenerManager,
    /// Stops every task the datapath spawns.
    pub cancel: CancellationToken,
}

impl GuestNat {
    /// Builds the datapath behind `host_fd`, the host end of the guest
    /// NIC's socketpair, using [`GuestNatOptions::default`] (`Permissive`
    /// egress and full packet pool).
    pub fn new(
        host_fd: OwnedFd,
        mtu: usize,
        dns: Option<&SharedDns>,
        proxy: Option<ProxyEnvironment>,
    ) -> Self {
        Self::with_options(host_fd, mtu, dns, proxy, GuestNatOptions::default())
    }

    /// Builds the datapath behind `host_fd` with explicit [`GuestNatOptions`].
    ///
    /// `mtu` is the MTU the guest NIC negotiates. `dns` shares name
    /// ownership with the host DNS service; without it the forwarder keeps
    /// its own registry. `proxy` tunnels guest egress; without it guest
    /// flows connect directly from the host.
    pub fn with_options(
        host_fd: OwnedFd,
        mtu: usize,
        dns: Option<&SharedDns>,
        proxy: Option<ProxyEnvironment>,
        options: GuestNatOptions,
    ) -> Self {
        let cancel = CancellationToken::new();
        let (reply_tx, reply_rx) = mpsc::channel::<Vec<u8>>(1024);
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let egress = HostEgress::new(
            GATEWAY_IP,
            GATEWAY_MAC,
            GUEST_IP,
            reply_tx,
            cancel.clone(),
            mtu,
        )
        .with_egress_policy(options.egress_policy.clone());
        let inbound = InboundListenerManager::new(cmd_tx);

        let dhcp_config = DhcpConfig::new(GATEWAY_IP, NETMASK)
            .with_pool_range(GUEST_IP, POOL_END)
            .with_dns_servers(vec![GATEWAY_IP]);
        let mut dns_config = DnsConfig::new(GATEWAY_IP);
        let dns_forwarder = match dns {
            Some(dns) => {
                dns_config.local_domain.clone_from(&dns.local_domain);
                DnsForwarder::with_shared_registry(dns_config, Arc::clone(&dns.registry))
            }
            None => DnsForwarder::new(dns_config),
        };

        let mut datapath = NetworkDatapath::new(
            host_fd,
            egress,
            reply_rx,
            cmd_rx,
            DhcpServer::new(dhcp_config),
            dns_forwarder,
            GATEWAY_IP,
            GUEST_IP,
            GATEWAY_MAC,
            cancel.clone(),
            mtu,
        );
        datapath.set_egress_policy(options.egress_policy);
        datapath.set_compact_pool(options.compact_pool);
        if let Some(proxy) = proxy {
            datapath.set_proxy_env(proxy);
        }
        Self {
            datapath,
            inbound,
            cancel,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcbox_packet::ethernet::{SynParams, build_tcp_syn_frame, build_udp_ip_ethernet};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::time::Duration;

    const GUEST_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];

    fn make_socketpair() -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` points to a valid two-element array for `socketpair`.
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair failed");
        // SAFETY: `socketpair` returned two fresh file descriptors owned by this call.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn write_frame(fd: i32, frame: &[u8]) {
        // SAFETY: `fd` is a live socketpair descriptor and `frame` is a valid byte slice.
        let n = unsafe { libc::send(fd, frame.as_ptr().cast(), frame.len(), 0) };
        assert_eq!(n, frame.len().cast_signed());
    }

    async fn read_frame(async_fd: &tokio::io::unix::AsyncFd<OwnedFd>) -> Vec<u8> {
        loop {
            let mut guard = async_fd.readable().await.unwrap();
            let mut buf = vec![0u8; 2048];
            // SAFETY: `async_fd` owns a live non-blocking socketpair fd and `buf` is valid.
            let n = unsafe {
                libc::recv(
                    async_fd.get_ref().as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n > 0 {
                buf.truncate(n as usize);
                return buf;
            }
            guard.clear_ready();
        }
    }

    fn nonblocking_async_fd(fd: OwnedFd) -> tokio::io::unix::AsyncFd<OwnedFd> {
        // SAFETY: `fd` is a valid file descriptor.
        unsafe {
            let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            assert_eq!(
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
                0
            );
        }
        // SAFETY: `AsyncFd` takes ownership of `fd` for the lifetime of the registration.
        unsafe { tokio::io::unix::AsyncFd::register(fd) }.unwrap()
    }

    #[tokio::test]
    async fn guest_nat_with_options_enforces_sandbox_restricted_and_disabled_policies() {
        assert_eq!(
            GuestNatOptions::default(),
            GuestNatOptions {
                egress_policy: EgressPolicy::Permissive,
                compact_pool: false,
            }
        );
        assert_eq!(
            GuestNatOptions::sandbox_default(),
            GuestNatOptions {
                egress_policy: EgressPolicy::sandbox_restricted(),
                compact_pool: true,
            }
        );

        let blocked_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let blocked_port = blocked_listener.local_addr().unwrap().port();
        let allowed_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let allowed_port = allowed_listener.local_addr().unwrap().port();

        // 1. SandboxRestricted with `allow_host_ports: {allowed_port}` + `compact_pool: true`.
        let (host_fd, guest_fd) = make_socketpair();
        let guest_async = nonblocking_async_fd(guest_fd);
        let nat = GuestNat::with_options(
            host_fd,
            1500,
            None,
            None,
            GuestNatOptions {
                egress_policy: EgressPolicy::sandbox_restricted()
                    .with_allow_host_ports([allowed_port]),
                compact_pool: true,
            },
        );
        assert!(nat.datapath.compact_pool);
        let cancel = nat.cancel.clone();
        let task = tokio::spawn(nat.datapath.run());

        // Blocked gateway port -> immediate TCP RST.
        let blocked_syn = build_tcp_syn_frame(&SynParams {
            src_ip: GUEST_IP,
            dst_ip: GATEWAY_IP,
            src_port: 41000,
            dst_port: blocked_port,
            seq: 100,
            src_mac: GUEST_MAC,
            dst_mac: GATEWAY_MAC,
            mss: 1460,
            wscale: None,
            sack_permitted: false,
        });
        write_frame(guest_async.get_ref().as_raw_fd(), &blocked_syn);
        let rst = tokio::time::timeout(Duration::from_secs(2), read_frame(&guest_async))
            .await
            .unwrap();
        assert_ne!(rst[47] & 0x04, 0, "blocked host port must draw TCP RST");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), blocked_listener.accept())
                .await
                .is_err()
        );

        // Explicitly allowed gateway port -> TCP SYN-ACK + host listener accept!
        let allowed_syn = build_tcp_syn_frame(&SynParams {
            src_ip: GUEST_IP,
            dst_ip: GATEWAY_IP,
            src_port: 41001,
            dst_port: allowed_port,
            seq: 200,
            src_mac: GUEST_MAC,
            dst_mac: GATEWAY_MAC,
            mss: 1460,
            wscale: None,
            sack_permitted: false,
        });
        write_frame(guest_async.get_ref().as_raw_fd(), &allowed_syn);
        let (_accepted, _) =
            tokio::time::timeout(Duration::from_secs(2), allowed_listener.accept())
                .await
                .unwrap()
                .unwrap();
        let syn_ack = tokio::time::timeout(Duration::from_secs(2), read_frame(&guest_async))
            .await
            .unwrap();
        assert_eq!(syn_ack[47] & 0x12, 0x12, "allowed host port must SYN-ACK");

        cancel.cancel();
        task.await.unwrap().unwrap();

        // 2. EgressPolicy::Disabled drops gateway DNS (:53) and rejects TCP with RST.
        let (host_fd2, guest_fd2) = make_socketpair();
        let guest_async2 = nonblocking_async_fd(guest_fd2);
        let shared = SharedDns {
            registry: Arc::default(),
            local_domain: Some("arcbox.local".into()),
        };
        let claim = arcbox_dns::claims::Claim::generated(
            "secret.arcbox.local".parse().unwrap(),
            "secret".into(),
            "test".into(),
        );
        shared
            .registry
            .write()
            .unwrap()
            .replace(
                "secret".into(),
                claim.into(),
                Some(Ipv4Addr::new(10, 0, 2, 77).into()),
            )
            .unwrap();
        let nat_disabled = GuestNat::with_options(
            host_fd2,
            1500,
            Some(&shared),
            None,
            GuestNatOptions {
                egress_policy: EgressPolicy::Disabled,
                compact_pool: true,
            },
        );
        let cancel2 = nat_disabled.cancel.clone();
        let task2 = tokio::spawn(nat_disabled.datapath.run());

        let mut dns_q = vec![0x99, 0x88, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        for label in ["secret", "arcbox", "local"] {
            dns_q.push(label.len() as u8);
            dns_q.extend_from_slice(label.as_bytes());
        }
        dns_q.extend_from_slice(&[0x00, 0x00, 0x01, 0x00, 0x01]);
        for frame in build_udp_ip_ethernet(
            GUEST_IP,
            GATEWAY_IP,
            53001,
            53,
            &dns_q,
            GUEST_MAC,
            GATEWAY_MAC,
            1500,
        ) {
            write_frame(guest_async2.get_ref().as_raw_fd(), &frame);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(80), read_frame(&guest_async2))
                .await
                .is_err(),
            "Disabled egress policy must drop gateway DNS queries"
        );

        cancel2.cancel();
        task2.await.unwrap().unwrap();
    }
}

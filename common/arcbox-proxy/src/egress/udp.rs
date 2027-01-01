//! UDP egress: per-flow host sockets, optionally routed through a SOCKS5 proxy.
//!
//! Each guest UDP flow gets a spawned task owning a [`UdpTransport`] — a direct
//! host `UdpSocket`, or a SOCKS5 UDP association when the proxy environment
//! applies. Replies are reframed as guest-bound L2 frames and pushed back over
//! the shared `reply_tx`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Instant;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use arcbox_fakeip::dns_log::DnsResolutionLog;
use arcbox_fakeip::proxy_detect::ProxyEnvironment;
use arcbox_packet::ethernet::{ETH_HEADER_LEN, build_udp_ip_ethernet};

use crate::socks5::Socks5UdpAssociation;

/// The egress transport for one UDP flow: a direct host socket, or a SOCKS5 UDP
/// association. Unifies the per-flow pump so the reply path is identical.
enum UdpTransport {
    Direct(UdpSocket),
    Socks {
        assoc: Socks5UdpAssociation,
        host: String,
        port: u16,
    },
}

impl UdpTransport {
    async fn send(&self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Direct(s) => s.send(data).await.map(|_| ()),
            Self::Socks { assoc, host, port } => assoc.send_to(data, host, *port).await.map(|_| ()),
        }
    }

    /// `Ok(Some(n))` = a deliverable payload of `n` bytes in `buf`; `Ok(None)` =
    /// a datagram that was received but isn't deliverable (fragmented / malformed)
    /// and should be skipped without tearing the flow down; `Err` = fatal.
    async fn recv(&self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        match self {
            Self::Direct(s) => s.recv(buf).await.map(Some),
            Self::Socks { assoc, .. } => assoc.recv_from(buf).await.map(|o| o.map(|(n, _, _)| n)),
        }
    }
}

/// Builds a flow's egress transport. `socks` = `Some((authority, target_host))`
/// routes via SOCKS5 UDP ASSOCIATE (the proxy resolves `target_host`); `None` is
/// a direct host socket connected to `connect_ip:dst_port`. Returns `None` (after
/// logging) on setup failure.
async fn build_udp_transport(
    socks: Option<(String, String)>,
    connect_ip: Ipv4Addr,
    dst_port: u16,
) -> Option<UdpTransport> {
    match socks {
        Some((authority, host)) => match Socks5UdpAssociation::associate(&authority).await {
            Ok(assoc) => Some(UdpTransport::Socks {
                assoc,
                host,
                port: dst_port,
            }),
            Err(e) => {
                tracing::warn!("UDP proxy: SOCKS5 UDP associate failed: {e}");
                None
            }
        },
        None => {
            let socket = match UdpSocket::bind("0.0.0.0:0").await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("UDP proxy: failed to bind socket: {e}");
                    return None;
                }
            };
            if let Err(e) = socket
                .connect(SocketAddr::V4(SocketAddrV4::new(connect_ip, dst_port)))
                .await
            {
                tracing::warn!("UDP proxy: failed to connect: {e}");
                return None;
            }
            Some(UdpTransport::Direct(socket))
        }
    }
}

/// Maximum concurrent outbound UDP flows tracked before LRU eviction.
const MAX_UDP_FLOWS: usize = 4096;

/// Per-flow UDP state.
struct UdpFlow {
    /// Last time traffic was seen on this flow.
    last_active: Instant,
    /// Monotonic access sequence for deterministic LRU eviction.
    last_seq: u64,
    /// Channel to send subsequent payloads to the flow's host socket task.
    payload_tx: mpsc::Sender<Vec<u8>>,
}

/// UDP proxy: per-flow host sockets.
pub(super) struct UdpProxy {
    /// Active flows keyed by (src_ip, src_port, dst_ip, dst_port).
    flows: HashMap<(Ipv4Addr, u16, Ipv4Addr, u16), UdpFlow>,
    max_flows: usize,
    next_seq: u64,
    reply_tx: mpsc::Sender<Vec<u8>>,
    gateway_mac: [u8; 6],
    /// Gateway IP — connections to this IP are translated to loopback
    /// so they reach host services (host.docker.internal support).
    gateway_ip: Ipv4Addr,
    /// Guest link MTU; replies above it are IPv4-fragmented.
    mtu: usize,
    /// Shared fake-IP → domain log; reverses a fake-IP destination before the
    /// proxy decision so UDP routes by domain like TCP. `None` = no reversal.
    pub(super) dns_log: Option<DnsResolutionLog>,
    /// Detected host proxy environment; a configured SOCKS proxy routes
    /// non-gateway, non-bypassed flows through it. `None` = always direct.
    pub(super) proxy_env: Option<ProxyEnvironment>,
    /// Outbound egress isolation policy.
    pub(super) policy: super::EgressPolicy,
}

impl UdpProxy {
    pub(super) fn new(
        reply_tx: mpsc::Sender<Vec<u8>>,
        gateway_mac: [u8; 6],
        gateway_ip: Ipv4Addr,
        mtu: usize,
    ) -> Self {
        Self {
            flows: HashMap::new(),
            max_flows: MAX_UDP_FLOWS,
            next_seq: 0,
            reply_tx,
            gateway_mac,
            gateway_ip,
            mtu,
            dns_log: None,
            proxy_env: None,
            policy: super::EgressPolicy::Permissive,
        }
    }

    #[inline]
    pub(super) fn flow_count(&self) -> usize {
        self.flows.len()
    }

    /// Proxies a UDP packet from the guest to the host network.
    pub(super) fn proxy_udp(
        &mut self,
        frame: &[u8],
        guest_mac: [u8; 6],
        cancel: CancellationToken,
    ) {
        // Parse and validate Ethernet + IPv4 + UDP headers.
        if frame.len() < ETH_HEADER_LEN + 28 || frame[12..14] != [0x08, 0x00] {
            return;
        }

        let ip_start = ETH_HEADER_LEN;
        if (frame[ip_start] >> 4) != 4 || frame[ip_start + 9] != 17 {
            return;
        }
        let ihl = ((frame[ip_start] & 0x0F) as usize) * 4;
        if ihl < 20 {
            return;
        }

        // Drop fragmented IPv4 packets (MF=0x2000 or non-zero fragment offset
        // 0x1FFF): non-initial fragments carry raw payload at `l4_start` rather
        // than a UDP header, and `FrameClassifier` reassembles valid datagrams
        // upstream before dispatching to `HostEgress`.
        let flags_frag = u16::from_be_bytes([frame[ip_start + 6], frame[ip_start + 7]]);
        if (flags_frag & 0x3FFF) != 0 {
            return;
        }

        let ip_total_len = u16::from_be_bytes([frame[ip_start + 2], frame[ip_start + 3]]) as usize;
        let Some(ip_end) = ip_start.checked_add(ip_total_len) else {
            return;
        };
        if ip_total_len < ihl + 8 || ip_end > frame.len() {
            return;
        }
        let l4_start = ip_start + ihl;

        let src_ip = Ipv4Addr::new(
            frame[ip_start + 12],
            frame[ip_start + 13],
            frame[ip_start + 14],
            frame[ip_start + 15],
        );
        let dst_ip = Ipv4Addr::new(
            frame[ip_start + 16],
            frame[ip_start + 17],
            frame[ip_start + 18],
            frame[ip_start + 19],
        );
        let src_port = u16::from_be_bytes([frame[l4_start], frame[l4_start + 1]]);
        let dst_port = u16::from_be_bytes([frame[l4_start + 2], frame[l4_start + 3]]);
        let udp_len = u16::from_be_bytes([frame[l4_start + 4], frame[l4_start + 5]]) as usize;

        if udp_len < 8 || l4_start + udp_len > ip_end {
            return;
        }

        let super::EgressAction::Allow {
            target_ip: std::net::IpAddr::V4(connect_ip),
        } = self
            .policy
            .evaluate_ip(dst_ip.into(), Some(dst_port), self.gateway_ip)
        else {
            return;
        };

        let recovered_domain = self.dns_log.as_ref().and_then(|log| log.lookup(dst_ip));
        if dst_ip != self.gateway_ip
            && let Some(ref domain) = recovered_domain
            && self
                .policy
                .check_proxy_target(domain, dst_port, self.gateway_ip)
                .is_err()
        {
            return;
        }
        let host = recovered_domain.unwrap_or_else(|| dst_ip.to_string());
        let socks = self.proxy_env.as_ref().and_then(|env| {
            if dst_ip == self.gateway_ip || env.should_bypass(&host) {
                return None;
            }
            env.socks_proxy
                .as_ref()
                .map(|p| (p.to_string(), host.clone()))
        });
        if socks.is_some()
            && self
                .policy
                .check_proxy_target(&host, dst_port, self.gateway_ip)
                .is_err()
        {
            return;
        }

        let payload = frame[l4_start + 8..l4_start + udp_len].to_vec();
        let flow_key = (src_ip, src_port, dst_ip, dst_port);

        // Existing flow: send payload through its channel.
        if let Some(flow) = self.flows.get_mut(&flow_key) {
            self.next_seq = self.next_seq.wrapping_add(1);
            flow.last_active = Instant::now();
            flow.last_seq = self.next_seq;
            if flow.payload_tx.try_send(payload).is_err() {
                // Task exited or channel full — remove stale flow so it
                // gets recreated on the next packet.
                self.flows.remove(&flow_key);
            }
            return;
        }

        if self.flows.len() >= self.max_flows {
            self.cleanup_stale_flows();
            while self.flows.len() >= self.max_flows {
                let Some(lru_key) = self
                    .flows
                    .iter()
                    .min_by_key(|(_, f)| f.last_seq)
                    .map(|(&k, _)| k)
                else {
                    break;
                };
                self.flows.remove(&lru_key);
            }
        }

        // New flow: create a channel and spawn a task that owns the socket.
        let (payload_tx, mut payload_rx) = mpsc::channel::<Vec<u8>>(64);
        self.next_seq = self.next_seq.wrapping_add(1);

        self.flows.insert(
            flow_key,
            UdpFlow {
                last_active: Instant::now(),
                last_seq: self.next_seq,
                payload_tx,
            },
        );

        let reply_tx = self.reply_tx.clone();
        let gateway_mac = self.gateway_mac;
        let mtu = self.mtu;

        tokio::spawn(async move {
            // Race the whole flow — including the SOCKS handshake, which can hang
            // on a slow proxy — against cancellation so a stalled setup never
            // outlives shutdown.
            let pump = async move {
                let transport = match build_udp_transport(socks, connect_ip, dst_port).await {
                    Some(t) => t,
                    None => return, // setup failed (already logged)
                };

                // Send the initial payload.
                if let Err(e) = transport.send(&payload).await {
                    tracing::warn!("UDP proxy: send failed: {}", e);
                    return;
                }

                let mut buf = vec![0u8; 65535];
                loop {
                    tokio::select! {
                        // Subsequent payloads from the same flow.
                        msg = payload_rx.recv() => match msg {
                            Some(data) => {
                                if let Err(e) = transport.send(&data).await {
                                    tracing::trace!("UDP proxy: send failed: {e}");
                                    return;
                                }
                            }
                            None => return, // Channel closed, flow removed.
                        },
                        // Replies from the remote host (or the proxy relay).
                        recv = tokio::time::timeout(
                            std::time::Duration::from_mins(1),
                            transport.recv(&mut buf),
                        ) => match recv {
                            Ok(Ok(Some(n))) => {
                                let reply_frames = build_udp_ip_ethernet(
                                    dst_ip,
                                    src_ip,
                                    dst_port,
                                    src_port,
                                    &buf[..n],
                                    gateway_mac,
                                    guest_mac,
                                    mtu,
                                );
                                for frame in reply_frames {
                                    if reply_tx.send(frame).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            // A fragmented / malformed relay datagram: skip it (the
                            // loop iterates), keeping the flow up.
                            Ok(Ok(None)) => {}
                            // Fatal socket error or the 60s idle timeout.
                            Ok(Err(_)) | Err(_) => return,
                        },
                    }
                }
            };

            tokio::select! {
                () = cancel.cancelled() => {}
                () = pump => {}
            }
        });
    }

    /// Removes flows inactive for more than 60 seconds or whose task exited.
    pub(super) fn cleanup_stale_flows(&mut self) {
        let now = Instant::now();
        self.flows.retain(|_, flow| {
            !flow.payload_tx.is_closed() && now.duration_since(flow.last_active).as_secs() < 60
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_egress_rejects_ipv6_before_ipv4_udp_dispatch() {
        let (tx, _rx) = mpsc::channel(1);
        let mut egress = super::super::HostEgress::new(
            Ipv4Addr::LOCALHOST,
            [2; 6],
            Ipv4Addr::LOCALHOST,
            tx,
            CancellationToken::new(),
            1500,
        );
        let mut frame = vec![0; ETH_HEADER_LEN + 48];
        let ip = &mut frame[ETH_HEADER_LEN..];
        ip[0] = 0x60;
        ip[4..6].copy_from_slice(&8u16.to_be_bytes());
        ip[6] = 17;
        ip[7] = 64;
        ip[9] = 17; // The IPv4 protocol offset points into the IPv6 source address.
        ip[23] = 1;
        ip[39] = 2;
        ip[40..42].copy_from_slice(&1234u16.to_be_bytes());
        ip[42..44].copy_from_slice(&53u16.to_be_bytes());
        ip[44..46].copy_from_slice(&8u16.to_be_bytes());
        let sum = arcbox_packet::checksum::checksum_add(&ip[8..40])
            + 8
            + 17
            + arcbox_packet::checksum::checksum_add(&ip[40..]);
        ip[46..48].copy_from_slice(&arcbox_packet::checksum::checksum_fold(sum).to_be_bytes());
        // No Tokio runtime: an invalid dispatch would try to spawn a socket task.
        for ether_type in [0x0800u16, 0x86dd] {
            frame[12..14].copy_from_slice(&ether_type.to_be_bytes());
            egress.handle_outbound(&frame, [4; 6]);
            assert!(egress.udp.flows.is_empty());
        }
    }

    use tokio_util::sync::CancellationToken;

    /// Builds a minimal Ethernet + IPv4 + UDP frame.
    fn make_udp_frame(
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let udp_len = 8 + payload.len();
        let ip_total = 20 + udp_len;
        let mut frame = vec![0u8; ETH_HEADER_LEN + ip_total];

        // Ethernet: EtherType = IPv4
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip = ETH_HEADER_LEN;
        // IPv4: version=4, IHL=5, total length, protocol=17 (UDP)
        frame[ip] = 0x45;
        frame[ip + 2..ip + 4].copy_from_slice(&(ip_total as u16).to_be_bytes());
        frame[ip + 8] = 64; // TTL
        frame[ip + 9] = 17; // UDP
        frame[ip + 12..ip + 16].copy_from_slice(&src_ip.octets());
        frame[ip + 16..ip + 20].copy_from_slice(&dst_ip.octets());

        let l4 = ip + 20;
        frame[l4..l4 + 2].copy_from_slice(&src_port.to_be_bytes());
        frame[l4 + 2..l4 + 4].copy_from_slice(&dst_port.to_be_bytes());
        frame[l4 + 4..l4 + 6].copy_from_slice(&(udp_len as u16).to_be_bytes());
        frame[l4 + 8..l4 + 8 + payload.len()].copy_from_slice(payload);
        frame
    }

    #[test]
    fn test_udp_proxy_cleanup_stale_flows() {
        let (tx, _rx) = mpsc::channel(16);
        let gw_ip = Ipv4Addr::new(192, 168, 64, 1);
        let gw_mac = [0x02, 0xAB, 0xCD, 0x00, 0x00, 0x01];
        let mut proxy = UdpProxy::new(tx, gw_mac, gw_ip, 1500);

        // Insert a flow that is already expired.
        let key = (
            Ipv4Addr::new(192, 168, 64, 2),
            1234,
            Ipv4Addr::new(8, 8, 8, 8),
            53,
        );
        let (payload_tx, _rx) = mpsc::channel::<Vec<u8>>(1);
        proxy.flows.insert(
            key,
            UdpFlow {
                last_active: Instant::now()
                    .checked_sub(std::time::Duration::from_secs(120))
                    .unwrap(),
                last_seq: 1,
                payload_tx,
            },
        );
        assert_eq!(proxy.flows.len(), 1);

        proxy.cleanup_stale_flows();
        assert_eq!(proxy.flows.len(), 0, "Stale flow should be cleaned up");
    }

    /// Verifies that a UDP packet destined for the gateway IP is delivered
    /// to a loopback listener via the gateway→localhost translation.
    #[tokio::test]
    async fn test_udp_proxy_gateway_translates_to_loopback() {
        let (reply_tx, _reply_rx) = mpsc::channel(64);
        let gw_ip = Ipv4Addr::new(10, 0, 2, 1);
        let gw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let mut proxy = UdpProxy::new(reply_tx, gw_mac, gw_ip, 1500);

        // Bind a UDP listener on loopback.
        let listener = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let payload = b"hello-host";
        let frame = make_udp_frame(
            Ipv4Addr::new(10, 0, 2, 15),
            gw_ip, // targeting gateway, should be translated to 127.0.0.1
            9999,
            port,
            payload,
        );
        let guest_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];

        proxy.proxy_udp(&frame, guest_mac, CancellationToken::new());

        // The proxy spawns a task — give it time to send.
        let mut buf = [0u8; 64];
        let len = tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv(&mut buf))
            .await
            .expect("timed out waiting for UDP packet")
            .expect("recv failed");

        assert_eq!(&buf[..len], payload);
    }

    /// With a SOCKS proxy in the env, a non-gateway flow is relayed through the
    /// SOCKS5 proxy (UDP ASSOCIATE) instead of a direct host socket; the echoed
    /// reply still comes back to the guest as an L2 frame.
    async fn udp_proxy_through_socks5(proxy_ip: std::net::IpAddr) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Mock SOCKS5 UDP proxy: control handshake + a UDP relay that echoes the
        // datagram (header preserved) back to the client.
        let listener = TcpListener::bind(SocketAddr::new(proxy_ip, 0))
            .await
            .unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let relay_addr = relay.local_addr().unwrap();
            let (mut ctrl, _) = listener.accept().await.unwrap();
            let mut g = [0u8; 3];
            ctrl.read_exact(&mut g).await.unwrap();
            ctrl.write_all(&[0x05, 0x00]).await.unwrap();
            let mut req = [0u8; 4];
            ctrl.read_exact(&mut req).await.unwrap();
            let mut rest = [0u8; 6];
            ctrl.read_exact(&mut rest).await.unwrap();
            let mut reply = vec![0x05, 0x00, 0x00, 0x01];
            match relay_addr.ip() {
                std::net::IpAddr::V4(v4) => reply.extend_from_slice(&v4.octets()),
                std::net::IpAddr::V6(_) => unreachable!("bound to v4"),
            }
            reply.extend_from_slice(&relay_addr.port().to_be_bytes());
            ctrl.write_all(&reply).await.unwrap();

            let mut buf = vec![0u8; 2048];
            let (n, client) = relay.recv_from(&mut buf).await.unwrap();
            relay.send_to(&buf[..n], client).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            drop(ctrl);
        });

        let (reply_tx, mut reply_rx) = mpsc::channel(16);
        let gw_ip = Ipv4Addr::new(10, 0, 2, 1);
        let gw_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let mut proxy = UdpProxy::new(reply_tx, gw_mac, gw_ip, 1500);
        let (phost, pport) = (proxy_addr.ip().to_string(), proxy_addr.port());
        proxy.proxy_env = Some(ProxyEnvironment {
            socks_proxy: Some(arcbox_fakeip::proxy_detect::ProxyConfig {
                host: phost,
                port: pport,
            }),
            ..Default::default()
        });

        // Non-gateway destination → routed through the SOCKS5 relay.
        let payload = b"proxied-udp";
        let frame = make_udp_frame(
            Ipv4Addr::new(10, 0, 2, 15),
            Ipv4Addr::new(1, 2, 3, 4),
            5000,
            9999,
            payload,
        );
        let guest_mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];
        proxy.proxy_udp(&frame, guest_mac, CancellationToken::new());

        let reply = tokio::time::timeout(std::time::Duration::from_secs(2), reply_rx.recv())
            .await
            .expect("timed out waiting for the proxied reply")
            .expect("reply frame");
        assert!(
            reply.ends_with(payload),
            "echoed payload returns to the guest via the SOCKS5 relay"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn udp_proxy_routes_through_socks5_when_configured() {
        udp_proxy_through_socks5(Ipv4Addr::LOCALHOST.into()).await;
    }

    #[tokio::test]
    async fn udp_proxy_uses_ipv6_socks5_control_endpoint() {
        udp_proxy_through_socks5(std::net::Ipv6Addr::LOCALHOST.into()).await;
    }

    #[tokio::test]
    async fn udp_proxy_drops_ipv4_fragments_and_evicts_lru_flows_at_capacity() {
        let (reply_tx, _reply_rx) = mpsc::channel(16);
        let gw_ip = Ipv4Addr::new(10, 0, 2, 1);
        let gw_mac = [0x02, 0, 0, 0, 0, 1];
        let guest_mac = [0x02, 0, 0, 0, 0, 99];
        let mut proxy = UdpProxy::new(reply_tx, gw_mac, gw_ip, 1500);
        proxy.max_flows = 2;

        // Both initial MF=1 fragment (`0x2000`) and non-initial fragment (`0x0001`)
        // must be dropped without creating flows.
        for frag in [0x2000u16, 0x0001u16, 0x2005u16] {
            let mut frame = make_udp_frame(Ipv4Addr::new(10, 0, 2, 2), gw_ip, 9000, 9999, b"frag");
            frame[ETH_HEADER_LEN + 6..ETH_HEADER_LEN + 8].copy_from_slice(&frag.to_be_bytes());
            proxy.proxy_udp(&frame, guest_mac, CancellationToken::new());
            assert_eq!(proxy.flow_count(), 0);
        }

        let listener = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = CancellationToken::new();

        let f1 = make_udp_frame(Ipv4Addr::new(10, 0, 2, 2), gw_ip, 10001, port, b"one");
        let f2 = make_udp_frame(Ipv4Addr::new(10, 0, 2, 2), gw_ip, 10002, port, b"two");
        let f3 = make_udp_frame(Ipv4Addr::new(10, 0, 2, 2), gw_ip, 10003, port, b"three");

        proxy.proxy_udp(&f1, guest_mac, cancel.clone());
        proxy.proxy_udp(&f2, guest_mac, cancel.clone());
        assert_eq!(proxy.flow_count(), 2);

        // Touch flow 10001 so flow 10002 becomes LRU.
        proxy.proxy_udp(&f1, guest_mac, cancel.clone());
        proxy.proxy_udp(&f3, guest_mac, cancel.clone());

        assert_eq!(proxy.flow_count(), 2);
        assert!(
            proxy
                .flows
                .contains_key(&(Ipv4Addr::new(10, 0, 2, 2), 10001, gw_ip, port))
        );
        assert!(
            !proxy
                .flows
                .contains_key(&(Ipv4Addr::new(10, 0, 2, 2), 10002, gw_ip, port)),
            "LRU UDP flow 10002 must be evicted"
        );
        assert!(
            proxy
                .flows
                .contains_key(&(Ipv4Addr::new(10, 0, 2, 2), 10003, gw_ip, port))
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn udp_proxy_enforces_permissive_and_sandbox_egress_policies() {
        let (reply_tx, _reply_rx) = mpsc::channel(16);
        let gw_ip = Ipv4Addr::new(10, 0, 2, 1);
        let gw_mac = [0x02, 0, 0, 0, 0, 1];
        let guest_mac = [0x02, 0, 0, 0, 0, 99];
        let mut proxy = UdpProxy::new(reply_tx, gw_mac, gw_ip, 1500);

        // Permissive must drop direct 127.0.0.1 and 0.0.0.0 packets.
        for forged in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
            let f = make_udp_frame(Ipv4Addr::new(10, 0, 2, 2), forged, 1111, 5353, b"x");
            proxy.proxy_udp(&f, guest_mac, CancellationToken::new());
            assert_eq!(proxy.flow_count(), 0);
        }

        // SandboxRestricted drops gateway_ip, private LAN, and SOCKS5 *.local SSRF,
        // and allows gateway_ip only on explicitly permitted host ports.
        let listener = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let allowed_port = listener.local_addr().unwrap().port();
        proxy.policy =
            super::super::EgressPolicy::sandbox_restricted().with_allow_host_ports([allowed_port]);
        let dns_log = DnsResolutionLog::new();
        let fake_ip = Ipv4Addr::new(198, 18, 0, 42);
        dns_log.record("internal-svc.local", &[fake_ip]);
        proxy.dns_log = Some(dns_log);

        for (dst, port) in [
            (gw_ip, allowed_port.wrapping_add(1)),
            (Ipv4Addr::new(192, 168, 1, 1), 53),
            (Ipv4Addr::new(169, 254, 169, 254), 80),
            (fake_ip, 8080),
        ] {
            let f = make_udp_frame(Ipv4Addr::new(10, 0, 2, 2), dst, 2222, port, b"blocked");
            proxy.proxy_udp(&f, guest_mac, CancellationToken::new());
            assert_eq!(proxy.flow_count(), 0, "{dst}:{port} must be dropped");
        }

        let cancel = CancellationToken::new();
        let ok_frame = make_udp_frame(
            Ipv4Addr::new(10, 0, 2, 2),
            gw_ip,
            2222,
            allowed_port,
            b"allowed-port",
        );
        proxy.proxy_udp(&ok_frame, guest_mac, cancel.clone());
        assert_eq!(proxy.flow_count(), 1);
        let mut buf = [0u8; 32];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), listener.recv(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"allowed-port");
        cancel.cancel();
    }
}

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::darwin::classifier::InterceptedKind;
use crate::darwin::egress::HostEgress;
use crate::darwin::inbound_relay::InboundCommand;
use crate::darwin::tcp_bridge::TcpBridge;
use crate::dhcp::DhcpServer;
use crate::dns::{DnsFastPath, DnsForwarder};
use crate::ethernet::{ETH_HEADER_LEN, build_udp_ip_ethernet};

use super::guest_tx::{DeliveryClass, GuestTx};

/// Dispatches an intercepted frame to the appropriate handler.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_intercepted_frame(
    intercepted: &crate::darwin::classifier::InterceptedFrame,
    guest_tx: &mut GuestTx,
    egress: &mut HostEgress,
    dhcp_server: &mut DhcpServer,
    dns_forwarder: &Arc<DnsForwarder>,
    dns_reply_tx: &mpsc::Sender<Vec<u8>>,
    dns_log: &crate::darwin::dns_log::DnsResolutionLog,
    cancel: &CancellationToken,
    gateway_ip: Ipv4Addr,
    gateway_mac: [u8; 6],
    guest_mac: [u8; 6],
    mtu: usize,
) {
    let frame = &intercepted.frame;
    match intercepted.kind {
        InterceptedKind::Dhcp => {
            if egress.egress_policy().allows_gateway_udp_service(
                Ipv4Addr::BROADCAST.into(),
                67,
                gateway_ip,
            ) {
                handle_dhcp(
                    frame,
                    guest_tx,
                    dhcp_server,
                    gateway_ip,
                    gateway_mac,
                    guest_mac,
                    mtu,
                );
            }
        }
        InterceptedKind::Dns => {
            if egress
                .egress_policy()
                .allows_gateway_udp_service(gateway_ip.into(), 53, gateway_ip)
            {
                handle_dns(
                    frame,
                    guest_tx,
                    dns_forwarder,
                    dns_reply_tx,
                    dns_log,
                    cancel,
                    gateway_ip,
                    gateway_mac,
                    guest_mac,
                    mtu,
                );
            }
        }
        InterceptedKind::Udp | InterceptedKind::Icmp => {
            egress.handle_outbound(frame, guest_mac);
        }
    }
}

/// Processes one inbound command from `InboundListenerManager`.
///
/// TCP accepted streams are registered with the handshake synthesizer; UDP
/// datagrams are routed through the socket proxy inbound path.
pub(super) fn process_inbound_cmd(
    cmd: InboundCommand,
    tcp_bridge: &mut TcpBridge,
    egress: &mut HostEgress,
    guest_ip: Ipv4Addr,
    gateway_ip: Ipv4Addr,
    guest_mac: Option<[u8; 6]>,
) {
    match cmd {
        InboundCommand::TcpAccepted {
            host_port,
            container_port,
            stream,
        } => {
            tracing::debug!(
                "Inbound TCP accepted: host_port={} guest_port={} peer={:?}",
                host_port,
                container_port,
                stream.peer_addr().ok(),
            );
            tcp_bridge.initiate_inbound(container_port, stream, guest_ip, gateway_ip);
        }
        cmd @ InboundCommand::UdpReceived { .. } => {
            let mac = guest_mac.unwrap_or([0xFF; 6]);
            egress.handle_inbound_command(cmd, mac);
        }
    }
}

/// Validated IPv4 + UDP header fields and exact UDP payload slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ParsedIpv4Udp<'a> {
    pub(super) src_ip: Ipv4Addr,
    pub(super) src_port: u16,
    pub(super) payload: &'a [u8],
}

/// Validates Ethernet + IPv4 + UDP bounds and slices the UDP payload strictly
/// by `udp_len`, stripping any trailing Ethernet padding (`V-10`).
pub(super) fn parse_ipv4_udp_datagram(frame: &[u8]) -> Option<ParsedIpv4Udp<'_>> {
    if frame.len() < ETH_HEADER_LEN + 20 + 8
        || frame[12..14] != [0x08, 0x00]
        || (frame[ETH_HEADER_LEN] >> 4) != 4
    {
        return None;
    }

    let ip_start = ETH_HEADER_LEN;
    let ihl = usize::from(frame[ip_start] & 0x0F) * 4;
    let ip_total_len = usize::from(u16::from_be_bytes([
        frame[ip_start + 2],
        frame[ip_start + 3],
    ]));
    let ip_end = ip_start.checked_add(ip_total_len)?;
    let l4_start = ip_start.checked_add(ihl)?;
    let payload_start = l4_start.checked_add(8)?;
    if ihl < 20 || payload_start > ip_end || ip_end > frame.len() {
        return None;
    }

    // Reassembled datagrams have fragment flags/offset cleared by
    // `FragmentReassembler`; drop raw unreassembled fragments defensively.
    let flags_frag = u16::from_be_bytes([frame[ip_start + 6], frame[ip_start + 7]]);
    if (flags_frag & 0x3FFF) != 0 {
        return None;
    }

    let udp_len = usize::from(u16::from_be_bytes([
        frame[l4_start + 4],
        frame[l4_start + 5],
    ]));
    let udp_end = l4_start.checked_add(udp_len)?;
    if udp_len < 8 || udp_end > ip_end {
        return None;
    }

    let src_ip = Ipv4Addr::new(
        frame[ip_start + 12],
        frame[ip_start + 13],
        frame[ip_start + 14],
        frame[ip_start + 15],
    );
    let src_port = u16::from_be_bytes([frame[l4_start], frame[l4_start + 1]]);
    Some(ParsedIpv4Udp {
        src_ip,
        src_port,
        payload: &frame[payload_start..udp_end],
    })
}

/// Handles a DHCP packet from the guest.
#[allow(clippy::too_many_arguments)] // all parameters are required context for DHCP frame handling
fn handle_dhcp(
    frame: &[u8],
    guest_tx: &mut GuestTx,
    dhcp_server: &mut DhcpServer,
    gateway_ip: Ipv4Addr,
    gateway_mac: [u8; 6],
    guest_mac: [u8; 6],
    mtu: usize,
) {
    let Some(udp) = parse_ipv4_udp_datagram(frame) else {
        return;
    };
    let dhcp_data = udp.payload;
    if dhcp_data.is_empty() {
        return;
    }
    tracing::info!("DHCP packet from guest ({} bytes)", dhcp_data.len());

    match dhcp_server.handle_packet(dhcp_data) {
        Ok(Some(reply)) => {
            let reply_frames = build_udp_ip_ethernet(
                gateway_ip,
                reply.destination,
                67,
                68,
                &reply.payload,
                gateway_mac,
                guest_mac,
                mtu,
            );
            for reply_frame in reply_frames {
                tracing::info!("Sending DHCP reply frame: {} bytes", reply_frame.len());
                guest_tx.send(reply_frame, DeliveryClass::Lossy);
            }
        }
        Ok(None) => {
            tracing::info!("DHCP: no response needed");
        }
        Err(e) => tracing::warn!("DHCP handling error: {}", e),
    }
}

#[derive(Clone, Copy)]
struct DnsReplyTarget {
    gateway_ip: Ipv4Addr,
    src_ip: Ipv4Addr,
    src_port: u16,
    gateway_mac: [u8; 6],
    guest_mac: [u8; 6],
    mtu: usize,
}

impl DnsReplyTarget {
    fn build_frames(self, payload: &[u8]) -> Vec<Vec<u8>> {
        build_udp_ip_ethernet(
            self.gateway_ip,
            self.src_ip,
            53,
            self.src_port,
            payload,
            self.gateway_mac,
            self.guest_mac,
            self.mtu,
        )
    }

    async fn send_async(self, tx: &mpsc::Sender<Vec<u8>>, payload: &[u8]) {
        for reply_frame in self.build_frames(payload) {
            if tx.send(reply_frame).await.is_err() {
                tracing::debug!("DNS reply channel closed");
                return;
            }
        }
    }
}

/// Handles a DNS query from the guest.
///
/// Local host mappings and [`DnsCache`] hits are resolved synchronously and
/// enqueued inline via `try_send` without spawning a task. Cache/local misses
/// are forwarded asynchronously via a spawned tokio task, keeping the
/// datapath event loop unblocked.
#[allow(clippy::too_many_arguments)] // all parameters are required context for DNS frame handling
fn handle_dns(
    frame: &[u8],
    guest_tx: &mut GuestTx,
    dns_forwarder: &Arc<DnsForwarder>,
    dns_reply_tx: &mpsc::Sender<Vec<u8>>,
    dns_log: &crate::darwin::dns_log::DnsResolutionLog,
    cancel: &CancellationToken,
    gateway_ip: Ipv4Addr,
    gateway_mac: [u8; 6],
    guest_mac: [u8; 6],
    mtu: usize,
) {
    let Some(udp) = parse_ipv4_udp_datagram(frame) else {
        return;
    };
    if udp.payload.is_empty() {
        return;
    }
    let target = DnsReplyTarget {
        gateway_ip,
        src_ip: udp.src_ip,
        src_port: udp.src_port,
        gateway_mac,
        guest_mac,
        mtu,
    };
    let dns_data = udp.payload;

    match dns_forwarder.resolve_fast_path(dns_data) {
        DnsFastPath::Immediate {
            response,
            from_cache,
        } => {
            if from_cache
                && let Some((domain, ips)) =
                    crate::darwin::dns_log::parse_dns_response_a_records(&response)
            {
                dns_log.record(&domain, &ips);
            }
            for reply_frame in target.build_frames(&response) {
                match dns_reply_tx.try_send(reply_frame) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(overflow)) => {
                        guest_tx.send(overflow, DeliveryClass::Lossy);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        tracing::debug!("DNS reply channel closed");
                        break;
                    }
                }
            }
            tracing::debug!(from_cache, "Sent inline DNS response to guest");
        }
        DnsFastPath::ForwardInstance { port, revision } => {
            let data = dns_data.to_vec();
            let forwarder = Arc::clone(dns_forwarder);
            let tx = dns_reply_tx.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let instance_addr = [SocketAddr::from((Ipv4Addr::LOCALHOST, port))];
                let result = tokio::select! {
                    r = forward_dns_async(&data, &instance_addr) => r,
                    () = cancel.cancelled() => return,
                };
                let payload = match result {
                    Ok(resp) if forwarder.verify_instance_authority(&data, port, revision) => {
                        Some(resp)
                    }
                    Ok(_) => {
                        tracing::warn!("DNS instance authority changed during forwarding");
                        build_dns_servfail_response(&data)
                    }
                    Err(e) => {
                        tracing::warn!("DNS instance forwarding failed: {e}");
                        build_dns_servfail_response(&data)
                    }
                };
                if let Some(payload) = payload {
                    target.send_async(&tx, &payload).await;
                }
            });
        }
        DnsFastPath::ForwardUpstream { upstreams } => {
            let data = dns_data.to_vec();
            let forwarder = Arc::clone(dns_forwarder);
            let tx = dns_reply_tx.clone();
            let log = dns_log.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let result = tokio::select! {
                    r = forward_dns_async(&data, &upstreams) => r,
                    () = cancel.cancelled() => return,
                };
                match result {
                    Ok(response) => {
                        forwarder.record_upstream_response(&data, &response);
                        if let Some((domain, ips)) =
                            crate::darwin::dns_log::parse_dns_response_a_records(&response)
                        {
                            tracing::debug!(
                                domain = %domain,
                                ips = ?ips,
                                "DNS resolution logged"
                            );
                            log.record(&domain, &ips);
                        }
                        target.send_async(&tx, &response).await;
                        tracing::debug!("Sent forwarded DNS response to guest");
                    }
                    Err(e) => {
                        tracing::warn!("DNS forwarding failed: {e}");
                        if let Some(servfail) = build_dns_servfail_response(&data) {
                            target.send_async(&tx, &servfail).await;
                        }
                    }
                }
            });
        }
    }
}

/// Forwards a raw DNS query to upstream servers using async I/O.
async fn forward_dns_async(data: &[u8], upstream: &[SocketAddr]) -> Result<Vec<u8>, String> {
    if data.len() < 12 {
        return Err("query too short".to_string());
    }
    let query_id = [data[0], data[1]];

    for addr in upstream {
        // A connected socket makes the kernel drop datagrams from anyone but
        // this upstream — a 16-bit txid alone is guessable by an off-path
        // attacker flooding the ephemeral port, so the source filter matters.
        let socket = tokio::net::UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| format!("bind failed: {e}"))?;
        if socket.connect(addr).await.is_err() || socket.send(data).await.is_err() {
            continue;
        }

        let mut buf = vec![0u8; 65535];
        match tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf)).await {
            Ok(Ok(len))
                if len >= 12
                    && (buf[2] & 0x80) != 0
                    && buf[0] == query_id[0]
                    && buf[1] == query_id[1] =>
            {
                return Ok(buf[..len].to_vec());
            }
            _ => {}
        }
    }

    Err("all upstream DNS servers failed".to_string())
}

/// Builds a minimal DNS SERVFAIL response from the raw query.
pub(super) fn build_dns_servfail_response(query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }

    // Parse first question section: QNAME + QTYPE + QCLASS.
    let mut offset = 12;
    while offset < query.len() {
        let label_len = query[offset] as usize;
        offset += 1;
        if label_len == 0 {
            break;
        }
        if offset + label_len > query.len() {
            return None;
        }
        offset += label_len;
    }
    if offset + 4 > query.len() {
        return None;
    }
    let question_end = offset + 4;

    let mut response = Vec::with_capacity(question_end);
    response.extend_from_slice(&query[..12]);

    // Preserve opcode + RD, set QR=1.
    response[2] = 0x80 | (query[2] & 0x79);
    // RA=1, RCODE=2(SERVFAIL).
    response[3] = 0x80 | 0x02;

    // Single-question response with no answers/authority/additional.
    response[4..6].copy_from_slice(&1u16.to_be_bytes());
    response[6..8].copy_from_slice(&0u16.to_be_bytes());
    response[8..10].copy_from_slice(&0u16.to_be_bytes());
    response[10..12].copy_from_slice(&0u16.to_be_bytes());

    response.extend_from_slice(&query[12..question_end]);
    Some(response)
}

//! ICMP egress: one host ICMP datagram socket per echo.
//!
//! macOS allows unprivileged `SOCK_DGRAM` + `IPPROTO_ICMP`; if even that is
//! denied the proxy disables ICMP (once, with a warning). The kernel rewrites the
//! ICMP identifier on DGRAM sockets, so the guest's original id is restored on
//! Echo Reply before the reply frame is built.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Type};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use arcbox_packet::ethernet::ETH_HEADER_LEN;

/// Minimum interval between identical `sendto` failure `WARN` logs.
const SEND_WARN_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Default)]
struct SendWarnThrottle {
    last: Mutex<Option<(Option<i32>, Instant)>>,
}

impl SendWarnThrottle {
    fn should_warn(&self, raw_os_error: Option<i32>, now: Instant) -> bool {
        let mut guard = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *guard {
            Some((prev_code, prev_at))
                if prev_code == raw_os_error
                    && now.saturating_duration_since(prev_at) < SEND_WARN_COOLDOWN =>
            {
                false
            }
            _ => {
                *guard = Some((raw_os_error, now));
                true
            }
        }
    }
}

/// Validated guest IPv4 ICMP Echo Request fields extracted from an L2 frame.
struct ParsedEchoRequest<'a> {
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    icmp_payload: &'a [u8],
    orig_icmp_id: [u8; 2],
}

/// Parses and validates an IPv4 ICMP Echo Request (`type == 8, code == 0`),
/// trimming any Ethernet trailer padding beyond `ip.total_length`.
///
/// Unprivileged macOS `SOCK_DGRAM` + `IPPROTO_ICMP` sockets only permit
/// `ICMP_ECHO` requests and fail `sendto` with `EINVAL` on other ICMP types
/// (such as Destination Unreachable emitted by the guest kernel when a local
/// UDP port closes).
fn parse_echo_request(frame: &[u8]) -> Option<ParsedEchoRequest<'_>> {
    let min_ip_end = ETH_HEADER_LEN.checked_add(20)?;
    if frame.len() < min_ip_end || frame[12..14] != [0x08, 0x00] {
        return None;
    }

    let ip_start = ETH_HEADER_LEN;
    if (frame[ip_start] >> 4) != 4 || frame[ip_start + 9] != 1 {
        return None;
    }
    let ihl = ((frame[ip_start] & 0x0F) as usize).checked_mul(4)?;
    if ihl < 20 {
        return None;
    }

    // Stateless single-frame ICMP egress does not reassemble IPv4 fragments:
    // reject both More Fragments (`0x2000`, initial fragments whose checksum
    // spans later fragments) and non-zero fragment offsets (`0x1FFF`).
    let frag_field = u16::from_be_bytes([frame[ip_start + 6], frame[ip_start + 7]]);
    if (frag_field & 0x3FFF) != 0 {
        return None;
    }

    let ip_total_len = u16::from_be_bytes([frame[ip_start + 2], frame[ip_start + 3]]) as usize;
    let min_total_len = ihl.checked_add(8)?;
    if ip_total_len < min_total_len {
        return None;
    }
    let ip_end = ip_start.checked_add(ip_total_len)?;
    if frame.len() < ip_end {
        return None;
    }

    let icmp_start = ip_start.checked_add(ihl)?;
    let icmp_payload = &frame[icmp_start..ip_end];
    let icmp_type = icmp_payload[0];
    let icmp_code = icmp_payload[1];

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
    if dst_ip.is_unspecified() {
        return None;
    }

    if icmp_type != 8 || icmp_code != 0 {
        tracing::trace!(
            icmp_type,
            icmp_code,
            %src_ip,
            %dst_ip,
            "ICMP proxy: ignoring non-echo-request packet"
        );
        return None;
    }

    let orig_icmp_id = [icmp_payload[4], icmp_payload[5]];
    Some(ParsedEchoRequest {
        src_ip,
        dst_ip,
        icmp_payload,
        orig_icmp_id,
    })
}

/// ICMP proxy: ICMP socket per echo.
pub(super) struct IcmpProxy {
    reply_tx: mpsc::Sender<Vec<u8>>,
    gateway_mac: [u8; 6],
    gateway_ip: Ipv4Addr,
    pub(super) policy: super::EgressPolicy,
    /// When true, ICMP proxying is disabled due to persistent permission errors.
    disabled: Arc<AtomicBool>,
    /// Ensures permission-denied warning is emitted only once.
    permission_warned: Arc<AtomicBool>,
    /// Cooldown throttle for `sendto` failure warnings.
    send_warn_throttle: Arc<SendWarnThrottle>,
}

impl IcmpProxy {
    pub(super) fn new(
        reply_tx: mpsc::Sender<Vec<u8>>,
        gateway_mac: [u8; 6],
        gateway_ip: Ipv4Addr,
    ) -> Self {
        Self {
            reply_tx,
            gateway_mac,
            gateway_ip,
            policy: super::EgressPolicy::Permissive,
            disabled: Arc::new(AtomicBool::new(false)),
            permission_warned: Arc::new(AtomicBool::new(false)),
            send_warn_throttle: Arc::new(SendWarnThrottle::default()),
        }
    }

    /// Proxies an ICMP Echo Request from the guest to the host.
    pub(super) fn proxy_icmp(&self, frame: &[u8], guest_mac: [u8; 6], cancel: CancellationToken) {
        if self.disabled.load(Ordering::Relaxed) {
            tracing::trace!("ICMP proxy: disabled, dropping frame");
            return;
        }
        tracing::trace!("ICMP proxy: received frame ({} bytes)", frame.len());

        let Some(parsed) = parse_echo_request(frame) else {
            return;
        };
        let src_ip = parsed.src_ip;
        let dst_ip = parsed.dst_ip;
        let super::EgressAction::Allow {
            target_ip: std::net::IpAddr::V4(connect_ip),
        } = self
            .policy
            .evaluate_ip(dst_ip.into(), None, self.gateway_ip)
        else {
            return;
        };
        let icmp_payload = parsed.icmp_payload.to_vec();
        // Save the guest's original ICMP identifier (bytes 4-5). macOS DGRAM
        // ICMP sockets rewrite this with a kernel-internal socket ID, so the
        // reply will carry the wrong value. We patch it back before forwarding.
        let orig_icmp_id = parsed.orig_icmp_id;
        let reply_tx = self.reply_tx.clone();
        let gateway_mac = self.gateway_mac;
        let disabled = Arc::clone(&self.disabled);
        let permission_warned = Arc::clone(&self.permission_warned);
        let send_warn_throttle = Arc::clone(&self.send_warn_throttle);

        tokio::spawn(async move {
            // On modern macOS, SOCK_RAW for ICMP requires elevated privileges.
            // Prefer SOCK_DGRAM + IPPROTO_ICMP to support unprivileged daemon.
            let icmp_socket = match socket2::Socket::new(
                Domain::IPV4,
                Type::DGRAM,
                Some(Protocol::ICMPV4),
            ) {
                Ok(s) => s,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        disabled.store(true, Ordering::Relaxed);
                        if !permission_warned.swap(true, Ordering::Relaxed) {
                            tracing::warn!(
                                "ICMP proxy disabled: failed to create ICMP datagram socket: {}",
                                e
                            );
                        }
                    } else {
                        tracing::debug!(
                            "ICMP proxy: failed to create ICMP datagram socket (will retry): {}",
                            e
                        );
                    }
                    return;
                }
            };

            icmp_socket.set_nonblocking(true).ok();
            let dst_addr: SocketAddr = SocketAddrV4::new(connect_ip, 0).into();

            match icmp_socket.send_to(&icmp_payload, &dst_addr.into()) {
                Ok(_) => {}
                Err(e) => {
                    if send_warn_throttle.should_warn(e.raw_os_error(), Instant::now()) {
                        tracing::warn!("ICMP proxy: sendto {} -> {} failed: {}", src_ip, dst_ip, e);
                    } else {
                        tracing::debug!(
                            "ICMP proxy: sendto {} -> {} failed (throttled): {}",
                            src_ip,
                            dst_ip,
                            e
                        );
                    }
                    return;
                }
            }

            // SAFETY: AsyncFd owns the socket until deregistration. No code closes or
            // replaces the file descriptor while the registration is active.
            let async_fd = match unsafe { AsyncFd::register(icmp_socket) } {
                Ok(fd) => fd,
                Err(e) => {
                    tracing::warn!("ICMP proxy: AsyncFd failed: {}", e);
                    return;
                }
            };

            let mut buf = vec![0u8; 65535];
            let recv_fut = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let readable = async_fd.readable().await;
                    match readable {
                        Ok(mut guard) => {
                            match guard.try_io(|inner| {
                                // SAFETY: reading into valid buffer from a raw socket fd.
                                let n = unsafe {
                                    libc::recv(
                                        inner.get_ref().as_raw_fd(),
                                        buf.as_mut_ptr().cast(),
                                        buf.len(),
                                        0,
                                    )
                                };
                                if n < 0 {
                                    Err(std::io::Error::last_os_error())
                                } else {
                                    Ok(n as usize)
                                }
                            }) {
                                Ok(Ok(n)) if n > 0 => return Ok(n),
                                Ok(Err(e)) => return Err(e),
                                _ => {} // WouldBlock, retry
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            });

            // Cancel promptly on datapath shutdown instead of waiting the
            // full 10 s recv timeout.
            let recv = tokio::select! {
                r = recv_fut => r,
                () = cancel.cancelled() => return,
            };

            match recv {
                Ok(Ok(n)) if n > 0 => {
                    let reply_packet = &buf[..n];
                    // Extract the ICMP payload from the reply. macOS DGRAM
                    // ICMP sockets return the full IPv4 packet whose dst IP
                    // is the *host's* real address — not the guest's. Always
                    // rebuild the frame with the correct src/dst so the guest
                    // network stack accepts it.
                    let mut icmp_data = extract_ipv4_icmp_payload(reply_packet)
                        .unwrap_or(reply_packet)
                        .to_vec();
                    // Restore the guest's original ICMP identifier that macOS
                    // replaced with its kernel-internal socket ID. Only patch
                    // Echo Reply (type 0) — bytes 4-5 are the identifier field
                    // only for Echo; other ICMP types use them for different
                    // purposes (e.g., redirect gateway address).
                    if icmp_data.len() >= 6 && icmp_data[0] == 0 {
                        icmp_data[4] = orig_icmp_id[0];
                        icmp_data[5] = orig_icmp_id[1];
                    }
                    let Some(reply_frame) = build_icmp_ipv4_ethernet(
                        dst_ip, // original dst becomes reply src
                        src_ip, // original src (guest) becomes reply dst
                        &icmp_data,
                        gateway_mac,
                        guest_mac,
                    ) else {
                        tracing::debug!(
                            len = icmp_data.len(),
                            "ICMP proxy: dropping oversized reply payload"
                        );
                        return;
                    };
                    if reply_tx.send(reply_frame).await.is_err() {
                        tracing::warn!("ICMP proxy: reply_tx channel closed");
                    }
                }
                _ => {
                    tracing::trace!(
                        "ICMP proxy: no reply (timeout/error) for {} -> {}",
                        src_ip,
                        dst_ip
                    );
                }
            }
        });
    }
}

/// Extracts the inner ICMP slice when `packet` carries an outer IPv4 ICMP header.
fn extract_ipv4_icmp_payload(packet: &[u8]) -> Option<&[u8]> {
    if packet.len() < 20 {
        return None;
    }
    let version = packet[0] >> 4;
    let ihl = ((packet[0] & 0x0F) as usize).checked_mul(4)?;
    if version != 4 || ihl < 20 || packet.len() < ihl || packet[9] != 1 {
        return None;
    }
    let total_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let end = if total_len >= ihl && total_len <= packet.len() {
        total_len
    } else {
        packet.len()
    };
    Some(&packet[ihl..end])
}

/// Builds an Ethernet frame containing an IPv4 ICMP packet, returning `None`
/// if `icmp_payload` exceeds the IPv4 16-bit `total_length` ceiling.
fn build_icmp_ipv4_ethernet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    icmp_payload: &[u8],
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
) -> Option<Vec<u8>> {
    let ip_total_len = 20usize.checked_add(icmp_payload.len())?;
    let ip_total_len_u16 = u16::try_from(ip_total_len).ok()?;
    let frame_len = ETH_HEADER_LEN.checked_add(ip_total_len)?;
    let mut frame = vec![0u8; frame_len];

    // Ethernet header
    frame[0..6].copy_from_slice(&dst_mac);
    frame[6..12].copy_from_slice(&src_mac);
    frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

    // IPv4 header (20 bytes, no options)
    let ip_start = ETH_HEADER_LEN;
    let ip = &mut frame[ip_start..ip_start + 20];
    ip[0] = 0x45; // Version 4, IHL 5
    ip[2..4].copy_from_slice(&ip_total_len_u16.to_be_bytes());
    ip[8] = 64; // TTL
    ip[9] = 1; // Protocol: ICMP
    ip[12..16].copy_from_slice(&src_ip.octets());
    ip[16..20].copy_from_slice(&dst_ip.octets());
    let ip_cksum = ipv4_checksum(ip);
    ip[10..12].copy_from_slice(&ip_cksum.to_be_bytes());

    // ICMP payload
    let icmp_start = ETH_HEADER_LEN + 20;
    frame[icmp_start..].copy_from_slice(icmp_payload);

    // Recompute ICMP checksum when header is present.
    if icmp_payload.len() >= 4 {
        frame[icmp_start + 2] = 0;
        frame[icmp_start + 3] = 0;
        let icmp_cksum = internet_checksum(&frame[icmp_start..]);
        frame[icmp_start + 2..icmp_start + 4].copy_from_slice(&icmp_cksum.to_be_bytes());
    }

    Some(frame)
}

/// Computes RFC 1071 checksum over bytes.
fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        sum += u32::from(u16::from_be_bytes([data[i], data[i + 1]]));
        i += 2;
    }
    if i < data.len() {
        sum += u32::from(data[i]) << 8;
    }
    while sum > 0xFFFF {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !sum as u16
}

/// Computes IPv4 header checksum while skipping the checksum field itself.
fn ipv4_checksum(header: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < header.len() {
        if i != 10 {
            sum += u32::from(u16::from_be_bytes([header[i], header[i + 1]]));
        }
        i += 2;
    }
    while sum > 0xFFFF {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !sum as u16
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::IcmpProxy;
    use crate::egress::ETH_HEADER_LEN;

    const GW_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 1);
    const GW_MAC: [u8; 6] = [0x02, 0xAB, 0xCD, 0x00, 0x00, 0x01];
    const GUEST_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];
    const GUEST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 2);
    /// Distinctive so a reply carrying the kernel's rewritten value is
    /// unmistakable rather than coincidentally equal.
    const ECHO_ID: [u8; 2] = [0x5A, 0xC3];
    const ECHO_SEQ: [u8; 2] = [0x00, 0x07];

    /// Ethernet + IPv4 + ICMP echo request addressed to `dst`.
    fn echo_request_frame(dst: Ipv4Addr) -> Vec<u8> {
        let mut icmp = vec![
            8,
            0, // type 8 (echo request), code 0
            0,
            0, // checksum, filled in below
            ECHO_ID[0],
            ECHO_ID[1],
            ECHO_SEQ[0],
            ECHO_SEQ[1],
        ];
        icmp.extend_from_slice(b"arcbox-icmp-probe");
        let checksum = super::internet_checksum(&icmp);
        icmp[2..4].copy_from_slice(&checksum.to_be_bytes());

        let total_len = (20 + icmp.len()) as u16;
        let mut frame = Vec::with_capacity(ETH_HEADER_LEN + total_len as usize);
        frame.extend_from_slice(&GW_MAC); // dst MAC (the gateway)
        frame.extend_from_slice(&GUEST_MAC); // src MAC
        frame.extend_from_slice(&[0x08, 0x00]); // EtherType IPv4

        frame.extend_from_slice(&[0x45, 0x00]); // v4, IHL 5, DSCP 0
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&[0x00, 0x00, 0x40, 0x00]); // id, flags/frag
        frame.extend_from_slice(&[64, 1]); // TTL, protocol ICMP
        frame.extend_from_slice(&[0x00, 0x00]); // header checksum (unchecked here)
        frame.extend_from_slice(&GUEST_IP.octets());
        frame.extend_from_slice(&dst.octets());
        frame.extend_from_slice(&icmp);
        frame
    }

    /// An echo request proxied to loopback comes back as an echo reply that
    /// still carries the guest's own identifier and sequence.
    ///
    /// `test_icmp_identifier_restore` covers the patch arithmetic on a
    /// hand-built packet; nothing exercised the socket path that makes the
    /// patch necessary in the first place. macOS `SOCK_DGRAM`+`IPPROTO_ICMP`
    /// rewrites the identifier with a kernel-internal socket id, so a reply
    /// arriving with `ECHO_ID` intact is the whole point.
    ///
    /// Needs an ICMP datagram socket, which is unprivileged on macOS — and
    /// the only CI job that runs tests is `runs-on: macos-26`, a full VM, so
    /// this runs there like any other test. If that job ever moves somewhere
    /// the socket is denied, `IcmpProxy` self-disables and never replies,
    /// which surfaces here as the 10 s timeout below; re-gate it then, with
    /// a reason that matches the CI of the day.
    #[tokio::test]
    async fn echo_request_round_trips_with_the_guest_identifier() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut proxy = IcmpProxy::new(tx, GW_MAC, GW_IP);

        // Forged direct 127.0.0.1 Echo Request is dropped under Permissive.
        proxy.proxy_icmp(
            &echo_request_frame(Ipv4Addr::LOCALHOST),
            GUEST_MAC,
            CancellationToken::new(),
        );
        // SandboxRestricted drops gateway ping unless `allow_host` is true.
        proxy.policy = crate::EgressPolicy::sandbox_restricted();
        proxy.proxy_icmp(
            &echo_request_frame(GW_IP),
            GUEST_MAC,
            CancellationToken::new(),
        );
        assert!(rx.try_recv().is_err());

        proxy.policy = crate::EgressPolicy::Permissive;
        let frame = echo_request_frame(GW_IP);
        proxy.proxy_icmp(&frame, GUEST_MAC, CancellationToken::new());

        let reply = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("an echo reply should arrive within 10s")
            .expect("reply channel stayed open");

        let ip_start = ETH_HEADER_LEN;
        let ihl = ((reply[ip_start] & 0x0F) as usize) * 4;
        let icmp = &reply[ip_start + ihl..];

        assert_eq!(icmp[0], 0, "reply must be ICMP type 0 (echo reply)");
        assert_eq!(
            &icmp[4..6],
            &ECHO_ID,
            "the guest's identifier must be restored, not the kernel's rewritten one"
        );
        assert_eq!(
            &icmp[6..8],
            &ECHO_SEQ,
            "the sequence number must survive the round trip"
        );
        assert_eq!(
            &reply[..6],
            &GUEST_MAC,
            "the reply frame must be addressed back to the guest"
        );
    }

    /// Verifies that the ICMP identifier restoration logic patches Echo Reply
    /// (type 0) packets but leaves other ICMP types untouched.
    #[test]
    fn test_icmp_identifier_restore() {
        // Build a minimal ICMP Echo Reply (type=0, code=0) with a "wrong"
        // identifier that simulates what macOS DGRAM ICMP sockets return.
        let orig_icmp_id: [u8; 2] = [0xAA, 0xBB];
        let wrong_id: [u8; 2] = [0x00, 0x42]; // kernel-rewritten value

        // ICMP Echo Reply: [type, code, checksum(2), id(2), seq(2), ...]
        let mut icmp_data: Vec<u8> = vec![
            0x00, // type: Echo Reply
            0x00, // code: 0
            0x00,
            0x00, // checksum (placeholder)
            wrong_id[0],
            wrong_id[1], // identifier (wrong)
            0x00,
            0x01, // sequence number
        ];

        // Apply the same patching logic used in proxy_icmp.
        if icmp_data.len() >= 6 && icmp_data[0] == 0 {
            icmp_data[4] = orig_icmp_id[0];
            icmp_data[5] = orig_icmp_id[1];
        }

        assert_eq!(
            [icmp_data[4], icmp_data[5]],
            orig_icmp_id,
            "Echo Reply identifier should be restored to the original guest value"
        );

        // Build an ICMP Destination Unreachable (type=3, code=1) — should NOT
        // be patched because bytes 4-5 have a different meaning.
        let mut icmp_unreach: Vec<u8> = vec![
            0x03, // type: Destination Unreachable
            0x01, // code: Host Unreachable
            0x00, 0x00, // checksum (placeholder)
            0x00, 0x00, // unused (bytes 4-5)
            0x00, 0x00, // next-hop MTU (bytes 6-7)
        ];

        let before = [icmp_unreach[4], icmp_unreach[5]];

        // Same patching logic — should be a no-op for type != 0.
        if icmp_unreach.len() >= 6 && icmp_unreach[0] == 0 {
            icmp_unreach[4] = orig_icmp_id[0];
            icmp_unreach[5] = orig_icmp_id[1];
        }

        assert_eq!(
            [icmp_unreach[4], icmp_unreach[5]],
            before,
            "Non-Echo ICMP types must not have their identifier bytes patched"
        );
    }

    #[test]
    fn parse_echo_request_rejects_non_echo_malformed_and_strips_eth_padding() {
        // Empty / truncated below Ethernet + IPv4 header must never panic.
        assert!(super::parse_echo_request(&[]).is_none());
        assert!(super::parse_echo_request(&[0u8; ETH_HEADER_LEN]).is_none());
        assert!(super::parse_echo_request(&[0u8; ETH_HEADER_LEN + 19]).is_none());

        // Valid Echo Request with 18 bytes of Ethernet trailer padding: payload
        // slice must exclude padding bytes past IPv4 total_length.
        let mut padded = echo_request_frame(Ipv4Addr::new(142, 251, 41, 10));
        let expected_icmp_len = padded.len() - (ETH_HEADER_LEN + 20);
        padded.extend_from_slice(&[0xEE; 18]);
        let parsed = super::parse_echo_request(&padded).expect("padded echo request is valid");
        assert_eq!(parsed.src_ip, GUEST_IP);
        assert_eq!(parsed.dst_ip, Ipv4Addr::new(142, 251, 41, 10));
        assert_eq!(parsed.orig_icmp_id, ECHO_ID);
        assert_eq!(parsed.icmp_payload.len(), expected_icmp_len);

        // ICMP Destination Unreachable (Type 3, Code 3: Port Unreachable) —
        // triggers EINVAL on macOS DGRAM ICMP sockets if not filtered out.
        let mut port_unreach = echo_request_frame(Ipv4Addr::new(142, 251, 41, 10));
        port_unreach[ETH_HEADER_LEN + 20] = 3;
        port_unreach[ETH_HEADER_LEN + 21] = 3;
        assert!(super::parse_echo_request(&port_unreach).is_none());

        // Echo Request with non-zero code, or Echo Reply (Type 0).
        let mut bad_code = echo_request_frame(Ipv4Addr::LOCALHOST);
        bad_code[ETH_HEADER_LEN + 21] = 1;
        assert!(super::parse_echo_request(&bad_code).is_none());

        let mut echo_reply = echo_request_frame(Ipv4Addr::LOCALHOST);
        echo_reply[ETH_HEADER_LEN + 20] = 0;
        assert!(super::parse_echo_request(&echo_reply).is_none());

        // Malformed IHL < 20 and oversized IPv4 total_length > frame.len().
        let mut bad_ihl = echo_request_frame(Ipv4Addr::LOCALHOST);
        bad_ihl[ETH_HEADER_LEN] = 0x44; // IHL = 16 bytes
        assert!(super::parse_echo_request(&bad_ihl).is_none());

        let mut oversized_total = echo_request_frame(Ipv4Addr::LOCALHOST);
        oversized_total[ETH_HEADER_LEN + 2..ETH_HEADER_LEN + 4]
            .copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(super::parse_echo_request(&oversized_total).is_none());

        // Non-initial IPv4 fragment (offset != 0) and initial fragment with
        // More Fragments (`MF = 0x2000`, offset == 0) must both be rejected.
        let mut fragment = echo_request_frame(Ipv4Addr::LOCALHOST);
        fragment[ETH_HEADER_LEN + 6..ETH_HEADER_LEN + 8].copy_from_slice(&0x0001u16.to_be_bytes());
        assert!(super::parse_echo_request(&fragment).is_none());

        let mut initial_mf_fragment = echo_request_frame(Ipv4Addr::LOCALHOST);
        initial_mf_fragment[ETH_HEADER_LEN + 6..ETH_HEADER_LEN + 8]
            .copy_from_slice(&0x2000u16.to_be_bytes());
        assert!(
            super::parse_echo_request(&initial_mf_fragment).is_none(),
            "initial fragment with MF=1 must not be proxied as a truncated whole Echo"
        );

        // Non-IPv4 EtherType, non-ICMP protocol, and unspecified 0.0.0.0 dst.
        let mut non_ipv4_eth = echo_request_frame(Ipv4Addr::LOCALHOST);
        non_ipv4_eth[12..14].copy_from_slice(&0x86DDu16.to_be_bytes());
        assert!(super::parse_echo_request(&non_ipv4_eth).is_none());

        let mut non_icmp_proto = echo_request_frame(Ipv4Addr::LOCALHOST);
        non_icmp_proto[ETH_HEADER_LEN + 9] = 17;
        assert!(super::parse_echo_request(&non_icmp_proto).is_none());

        let unspecified_dst = echo_request_frame(Ipv4Addr::UNSPECIFIED);
        assert!(super::parse_echo_request(&unspecified_dst).is_none());

        // Oversized reply payload (> 65515 bytes) returns None instead of wrapping u16.
        assert!(
            super::build_icmp_ipv4_ethernet(
                Ipv4Addr::LOCALHOST,
                GUEST_IP,
                &vec![0u8; 65_516],
                GW_MAC,
                GUEST_MAC,
            )
            .is_none()
        );
    }

    #[test]
    fn send_warn_throttle_suppresses_duplicates_until_cooldown_or_new_errno() {
        let throttle = super::SendWarnThrottle::default();
        let t0 = std::time::Instant::now();

        assert!(throttle.should_warn(Some(libc::ENETUNREACH), t0));
        assert!(
            !throttle.should_warn(Some(libc::ENETUNREACH), t0 + Duration::from_secs(10)),
            "same errno within cooldown must be suppressed"
        );
        assert!(
            throttle.should_warn(Some(libc::EHOSTUNREACH), t0 + Duration::from_secs(10)),
            "different errno must warn immediately"
        );
        assert!(
            throttle.should_warn(
                Some(libc::EHOSTUNREACH),
                t0 + Duration::from_secs(10) + super::SEND_WARN_COOLDOWN
            ),
            "same errno after cooldown elapses must warn again"
        );
    }
}

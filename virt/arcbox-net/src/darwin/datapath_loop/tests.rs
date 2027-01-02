use super::fd::{fd_read, fd_write, set_nonblocking, write_to_guest};
use super::guest_tx::{DeliveryClass, GuestTx, LOSSY_QUEUE_CAP};
use super::intercept::{
    build_dns_servfail_response, handle_intercepted_frame, parse_ipv4_udp_datagram,
};
use super::*;
use std::os::fd::{FromRawFd, RawFd};

mod control;

/// Creates a SOCK_DGRAM socketpair, returning (fd_a, fd_b) as OwnedFds.
fn socketpair() -> (OwnedFd, OwnedFd) {
    let mut fds: [i32; 2] = [0; 2];
    // SAFETY: valid pointer to 2-element array.
    let ret = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) };
    assert_eq!(ret, 0, "socketpair() failed");
    // SAFETY: fds are valid file descriptors from socketpair.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

/// Shrinks a socket's send/receive buffers so overflow is reached quickly.
fn shrink_socket_buffers(fd: RawFd) {
    let size: libc::c_int = 8192;
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: setsockopt on a valid fd with a valid c_int payload.
        let ret = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&raw const size).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(ret, 0, "setsockopt failed");
    }
}

/// Sends reliable frames until the socketpair overflows and a backlog forms.
/// Returns the number of frames sent. Panics if overflow is never reached.
fn send_until_backlog(tx: &mut GuestTx, fd: RawFd, frame: &[u8]) -> usize {
    let mut sent = 0usize;
    for _ in 0..10_000 {
        tx.send(frame.to_vec(), DeliveryClass::Reliable);
        sent += 1;
        tx.flush(fd);
        if tx.has_backlog() {
            return sent;
        }
    }
    panic!("socketpair never overflowed; cannot exercise backpressure");
}

#[test]
fn test_set_nonblocking() {
    let (a, _b) = socketpair();
    set_nonblocking(a.as_raw_fd()).unwrap();

    // SAFETY: fcntl on a valid fd.
    let flags = unsafe { libc::fcntl(a.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0);
    assert_ne!(flags & libc::O_NONBLOCK, 0, "O_NONBLOCK should be set");
}

#[test]
fn test_fd_read_write_roundtrip() {
    let (a, b) = socketpair();
    let data = b"hello network";

    // SAFETY: writing from valid buffer to valid fd.
    let n = unsafe { libc::write(b.as_raw_fd(), data.as_ptr().cast(), data.len()) };
    assert_eq!(n as usize, data.len());

    let mut buf = [0u8; 64];
    let n = fd_read(a.as_raw_fd(), &mut buf).unwrap();
    assert_eq!(n, data.len());
    assert_eq!(&buf[..n], data);
}

#[tokio::test]
async fn test_write_to_guest_roundtrip() {
    let (a, b) = socketpair();

    set_nonblocking(a.as_raw_fd()).unwrap();
    // SAFETY: FdWrapper owns a until deregistration; the test only reads and writes the socketpair.
    let guest_async = unsafe { AsyncFd::register(FdWrapper(a)) }.unwrap();

    let frame = b"test ethernet frame data";
    write_to_guest(&guest_async, frame);

    let mut buf = [0u8; 128];
    let n = fd_read(b.as_raw_fd(), &mut buf).unwrap();
    assert_eq!(n, frame.len());
    assert_eq!(&buf[..n], frame.as_slice());
}

#[test]
fn test_fd_write_roundtrip() {
    let (a, b) = socketpair();
    let data = b"fd_write test data";
    let n = fd_write(b.as_raw_fd(), data).unwrap();
    assert_eq!(n, data.len());

    let mut buf = [0u8; 64];
    let n = fd_read(a.as_raw_fd(), &mut buf).unwrap();
    assert_eq!(&buf[..n], data);
}

#[test]
fn guest_tx_flush_delivers_a_queued_frame() {
    let (a, b) = socketpair();
    set_nonblocking(a.as_raw_fd()).unwrap();

    let mut tx = GuestTx::new(None);
    let frame_data = b"queued frame".to_vec();
    tx.send(frame_data.clone(), DeliveryClass::Reliable);
    assert_eq!(tx.stats.tx_syscalls, 0, "send must not touch the fd");

    tx.flush(a.as_raw_fd());
    assert!(!tx.has_backlog(), "queue should be empty after a flush");

    let mut buf = [0u8; 128];
    let n = fd_read(b.as_raw_fd(), &mut buf).unwrap();
    assert_eq!(&buf[..n], frame_data.as_slice());
}

/// The point of ABX-313: a burst produced within one event-loop iteration
/// costs one syscall, not one per frame — and still arrives in order.
#[test]
fn guest_tx_flush_batches_a_burst_into_one_syscall() {
    let (a, b) = socketpair();
    set_nonblocking(a.as_raw_fd()).unwrap();

    let mut tx = GuestTx::new(None);
    const BURST: u8 = 32;
    for i in 0..BURST {
        tx.send(vec![i; 64], DeliveryClass::Reliable);
    }

    tx.flush(a.as_raw_fd());

    assert!(!tx.has_backlog(), "the whole burst should fit");
    assert_eq!(u64::from(BURST), tx.stats.tx_frames);
    assert_eq!(
        tx.stats.tx_syscalls, 1,
        "{BURST} frames must cost a single sendmsg_x"
    );

    let mut buf = [0u8; 128];
    for i in 0..BURST {
        let n = fd_read(b.as_raw_fd(), &mut buf).unwrap();
        assert_eq!(n, 64);
        assert_eq!(buf[0], i, "batched frames must arrive in send order");
    }
}

/// Regression test for the container-egress black hole: when the socketpair
/// overflows (macOS returns `ENOBUFS`, not `EAGAIN`), reliable frames must
/// be queued — never dropped — and delivered in order once the peer drains.
/// The shim has no retransmission, so a single lost frame stalls its TCP
/// connection permanently.
#[test]
fn guest_tx_reliable_survives_socketpair_overflow() {
    let (a, b) = socketpair();
    set_nonblocking(a.as_raw_fd()).unwrap();
    set_nonblocking(b.as_raw_fd()).unwrap();
    shrink_socket_buffers(a.as_raw_fd());
    shrink_socket_buffers(b.as_raw_fd());

    let mut tx = GuestTx::new(None);
    // Each frame carries its sequence number so ordering is verifiable.
    let make_frame = |seq: u32| {
        let mut f = vec![0xAB_u8; 2048];
        f[..4].copy_from_slice(&seq.to_be_bytes());
        f
    };

    // Queue in bursts so the batched write — not just the single-write
    // fallback — is what overruns the socketpair.
    let mut sent = 0usize;
    for _ in 0..1_000 {
        for _ in 0..16 {
            tx.send(make_frame(sent as u32), DeliveryClass::Reliable);
            sent += 1;
        }
        tx.flush(a.as_raw_fd());
        if tx.has_backlog() {
            break;
        }
    }
    assert!(tx.has_backlog(), "socketpair never overflowed");
    // The retry timer must always be armed for a pending backlog — it is
    // the safety net against unreliable datagram writability signals.
    assert!(tx.awaits_retry(), "backlog must arm the retry timer");
    // Keep producing while blocked — everything must queue.
    for _ in 0..16 {
        tx.send(make_frame(sent as u32), DeliveryClass::Reliable);
        sent += 1;
    }

    // Alternately drain the peer and retry until everything is delivered.
    let mut buf = vec![0u8; 4096];
    let mut received = 0usize;
    let mut idle_rounds = 0;
    while received < sent && idle_rounds < 1_000 {
        let mut progressed = false;
        while let Ok(n) = fd_read(b.as_raw_fd(), &mut buf) {
            if n == 0 {
                break;
            }
            assert_eq!(
                u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
                received as u32,
                "frames must arrive in send order"
            );
            received += 1;
            progressed = true;
        }
        tx.flush(a.as_raw_fd());
        if !progressed {
            idle_rounds += 1;
        }
    }

    assert_eq!(received, sent, "reliable frames were lost across overflow");
    assert!(!tx.has_backlog(), "queue must fully drain");
    assert!(
        tx.stats.enobufs_events + tx.stats.would_block_events >= 1,
        "the overflow path was never exercised"
    );
    assert_eq!(tx.stats.lossy_dropped, 0);
    assert_eq!(tx.stats.io_errors, 0);
    assert_eq!(tx.stats.short_writes, 0);
}

/// Lossy frames are bounded at `LOSSY_QUEUE_CAP` and dropped beyond it;
/// reliable frames are still accepted past the cap.
#[test]
fn guest_tx_lossy_capped_reliable_uncapped() {
    let (a, b) = socketpair();
    set_nonblocking(a.as_raw_fd()).unwrap();
    set_nonblocking(b.as_raw_fd()).unwrap();
    shrink_socket_buffers(a.as_raw_fd());
    shrink_socket_buffers(b.as_raw_fd());

    let mut tx = GuestTx::new(None);
    let frame = vec![0xCD_u8; 2048];
    send_until_backlog(&mut tx, a.as_raw_fd(), &frame);

    for _ in 0..(LOSSY_QUEUE_CAP + 100) {
        tx.send(frame.clone(), DeliveryClass::Lossy);
    }
    assert!(
        tx.stats.lossy_dropped >= 100,
        "lossy frames must drop at the cap (dropped: {})",
        tx.stats.lossy_dropped
    );

    let hwm_before = tx.stats.queue_high_water;
    tx.send(frame.clone(), DeliveryClass::Reliable);
    assert!(
        tx.stats.queue_high_water > hwm_before,
        "reliable frames must still be accepted past the lossy cap"
    );
}

#[test]
fn test_build_dns_servfail_response() {
    let query = vec![
        0x12, 0x34, // ID
        0x01, 0x00, // Flags (RD)
        0x00, 0x01, // QDCOUNT
        0x00, 0x00, // ANCOUNT
        0x00, 0x00, // NSCOUNT
        0x00, 0x00, // ARCOUNT
        0x01, b'a', // QNAME label "a"
        0x00, // root
        0x00, 0x01, // QTYPE A
        0x00, 0x01, // QCLASS IN
    ];

    let response = build_dns_servfail_response(&query).expect("should build servfail");
    assert_eq!(response[0..2], query[0..2]); // ID preserved
    assert_eq!(response[2] & 0x80, 0x80); // QR=1
    assert_eq!(response[3] & 0x0F, 0x02); // RCODE=SERVFAIL
    assert_eq!(&response[4..6], &1u16.to_be_bytes()); // QDCOUNT=1
    assert_eq!(&response[6..8], &0u16.to_be_bytes()); // ANCOUNT=0
    assert_eq!(&response[8..10], &0u16.to_be_bytes()); // NSCOUNT=0
    assert_eq!(&response[10..12], &0u16.to_be_bytes()); // ARCOUNT=0
    assert_eq!(&response[12..], &query[12..]); // Question echoed
}

const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 1);
const GUEST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 2);
const GATEWAY_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
const GUEST_MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];

/// A datapath on 192.168.64.0/24 and the guest end of its socketpair.
fn fixture(cancel: &CancellationToken) -> (NetworkDatapath, tokio::net::UnixDatagram) {
    let (datapath, guest, _inbound) = fixture_with_inbound(cancel);
    (datapath, guest)
}

/// [`fixture`] and the sender host listeners hand accepted connections to.
fn fixture_with_inbound(
    cancel: &CancellationToken,
) -> (
    NetworkDatapath,
    tokio::net::UnixDatagram,
    mpsc::Sender<InboundCommand>,
) {
    let (host_fd, guest_fd) = socketpair();
    let guest = std::os::unix::net::UnixDatagram::from(guest_fd);
    guest.set_nonblocking(true).unwrap();
    let guest = tokio::net::UnixDatagram::from_std(guest).unwrap();
    let (reply_tx, reply_rx) = mpsc::channel(16);
    let (cmd_tx, cmd_rx) = mpsc::channel(1);
    let datapath = NetworkDatapath::new(
        host_fd,
        HostEgress::new(
            GATEWAY_IP,
            GATEWAY_MAC,
            GUEST_IP,
            reply_tx,
            cancel.clone(),
            1500,
        ),
        reply_rx,
        cmd_rx,
        DhcpServer::new(crate::dhcp::DhcpConfig::new(
            GATEWAY_IP,
            Ipv4Addr::new(255, 255, 255, 0),
        )),
        DnsForwarder::new(crate::dns::DnsConfig::default()),
        GATEWAY_IP,
        GUEST_IP,
        GATEWAY_MAC,
        cancel.clone(),
        1500,
    );
    (datapath, guest, cmd_tx)
}

#[tokio::test(flavor = "current_thread")]
async fn guest_batch_promotes_handshake_before_following_payload() {
    use arcbox_packet::ethernet::{
        SynParams, TcpFrameParams, build_tcp_ack_frame, build_tcp_data_frame, build_tcp_fin_frame,
        build_tcp_syn_frame,
    };
    use tokio::io::AsyncReadExt;

    let (gateway_ip, guest_ip, gateway_mac, guest_mac) =
        (GATEWAY_IP, GUEST_IP, GATEWAY_MAC, GUEST_MAC);
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let (datapath, guest) = fixture(&cancel);
    let running = tokio::spawn(datapath.run());
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        let mut params = TcpFrameParams {
            src_ip: guest_ip,
            dst_ip: gateway_ip,
            src_port: 40400,
            dst_port: listener.local_addr().unwrap().port(),
            seq: 1001,
            ack: 0,
            window: 65535,
            src_mac: guest_mac,
            dst_mac: gateway_mac,
        };
        let syn = build_tcp_syn_frame(&SynParams {
            src_ip: params.src_ip,
            dst_ip: params.dst_ip,
            src_port: params.src_port,
            dst_port: params.dst_port,
            seq: params.seq - 1,
            src_mac: guest_mac,
            dst_mac: gateway_mac,
            mss: 1460,
            wscale: None,
            sack_permitted: false,
        });
        assert_eq!(fd_write(guest.as_raw_fd(), &syn).unwrap(), syn.len());
        let (mut upstream, _) = listener.accept().await.unwrap();
        let mut frame = [0; 1500];
        let n = guest.recv(&mut frame).await.unwrap();
        assert!(n >= 54);
        assert_eq!(frame[47], 0x12);
        params.ack = u32::from_be_bytes(frame[38..42].try_into().unwrap()).wrapping_add(1);

        // No await here: the current-thread runtime delivers all four frames in one source drain.
        let ack = build_tcp_ack_frame(&params);
        assert_eq!(fd_write(guest.as_raw_fd(), &ack).unwrap(), ack.len());
        let payload = b"first segment;second segment";
        for part in [&payload[..14], &payload[14..]] {
            let data = build_tcp_data_frame(&params, part);
            assert_eq!(fd_write(guest.as_raw_fd(), &data).unwrap(), data.len());
            params.seq += u32::try_from(part.len()).unwrap();
        }
        let fin = build_tcp_fin_frame(&params);
        assert_eq!(fd_write(guest.as_raw_fd(), &fin).unwrap(), fin.len());

        let mut received = Vec::new();
        upstream.read_to_end(&mut received).await.unwrap();
        assert_eq!(
            received, payload,
            "payload must arrive once, without guest retransmission"
        );
        loop {
            let n = guest.recv(&mut frame).await.unwrap();
            assert!(n >= 54);
            let ack = u32::from_be_bytes(frame[42..46].try_into().unwrap());
            assert!(ack <= params.seq + 1, "ACK must not exceed payload and FIN");
            if ack == params.seq + 1 {
                break;
            }
        }
    })
    .await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    result.expect("one guest batch must deliver payload and FIN after handshake promotion");
}

#[tokio::test(flavor = "current_thread")]
async fn forged_direct_loopback_syn_from_guest_is_blocked() {
    use arcbox_packet::ethernet::{SynParams, build_tcp_syn_frame};

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let dst_port = listener.local_addr().unwrap().port();
    let cancel = CancellationToken::new();
    let (datapath, guest) = fixture(&cancel);
    let running = tokio::spawn(datapath.run());

    let result = tokio::time::timeout(Duration::from_secs(2), async {
        let syn = build_tcp_syn_frame(&SynParams {
            src_ip: GUEST_IP,
            dst_ip: Ipv4Addr::LOCALHOST,
            src_port: 40401,
            dst_port,
            seq: 5000,
            src_mac: GUEST_MAC,
            dst_mac: GATEWAY_MAC,
            mss: 1460,
            wscale: None,
            sack_permitted: false,
        });
        assert_eq!(fd_write(guest.as_raw_fd(), &syn).unwrap(), syn.len());

        let mut frame = [0u8; 1500];
        let n = guest.recv(&mut frame).await.unwrap();
        assert!(n >= 54, "expected TCP RST frame, got {n} bytes");
        assert_ne!(
            frame[47] & 0x04,
            0,
            "forged direct 127.0.0.1 SYN must draw RST, got flags {:#04x}",
            frame[47]
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "host loopback listener must never see forged direct 127.0.0.1 guest SYN"
        );
    })
    .await;

    cancel.cancel();
    running.await.unwrap().unwrap();
    result.expect("forged direct loopback SYN check must complete");
}

/// Builds a raw Ethernet + IPv4 + UDP frame to `GATEWAY_IP:53` for bounds testing.
fn build_raw_ipv4_udp_frame(
    ihl_words: u8,
    ip_total_len: u16,
    flags_frag: u16,
    src_port: u16,
    udp_len: u16,
    payload: &[u8],
    trailing_pad: usize,
) -> Vec<u8> {
    let ihl_bytes = usize::from(ihl_words).max(5) * 4;
    let mut frame = Vec::with_capacity(14 + ihl_bytes + 8 + payload.len() + trailing_pad);
    frame.extend_from_slice(&GATEWAY_MAC);
    frame.extend_from_slice(&GUEST_MAC);
    frame.extend_from_slice(&[0x08, 0x00]);
    let ip_start = frame.len();
    frame.resize(ip_start + ihl_bytes, 0);
    frame[ip_start] = 0x40 | (ihl_words & 0x0F);
    frame[ip_start + 2..ip_start + 4].copy_from_slice(&ip_total_len.to_be_bytes());
    frame[ip_start + 6..ip_start + 8].copy_from_slice(&flags_frag.to_be_bytes());
    frame[ip_start + 8] = 64;
    frame[ip_start + 9] = 17;
    frame[ip_start + 12..ip_start + 16].copy_from_slice(&GUEST_IP.octets());
    frame[ip_start + 16..ip_start + 20].copy_from_slice(&GATEWAY_IP.octets());
    frame.extend_from_slice(&src_port.to_be_bytes());
    frame.extend_from_slice(&53u16.to_be_bytes());
    frame.extend_from_slice(&udp_len.to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(payload);
    frame.resize(frame.len() + trailing_pad, 0);
    frame
}

#[tokio::test]
async fn dns_and_dhcp_intercept_reject_malformed_bounds_without_panicking() {
    use crate::darwin::classifier::{InterceptedFrame, InterceptedKind};
    use crate::datapath::FrameBuf;

    // Exact audit crash reproducer: IHL=0 with a 24-byte frame (dns_start=22 < 24,
    // previously panicked reading frame[ip_start + 15] at index 29).
    let mut ihl_zero_24 = vec![0u8; 24];
    ihl_zero_24[12..14].copy_from_slice(&[0x08, 0x00]);
    ihl_zero_24[14] = 0x40; // IPv4 version=4, IHL=0
    assert!(parse_ipv4_udp_datagram(&ihl_zero_24).is_none());

    let query = [
        0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, b'a', 0x00,
        0x00, 0x01, 0x00, 0x01,
    ];
    let valid_udp_len = (8 + query.len()) as u16;
    let valid_ip_len = 20 + valid_udp_len;

    let mut malformed_cases = vec![vec![], vec![0u8; 10], ihl_zero_24];
    for (ihl, ip_len, frag, udp_len, pad) in [
        (4, valid_ip_len, 0, valid_udp_len, 0),      // IHL = 16 < 20
        (15, valid_ip_len, 0, valid_udp_len, 0),     // IHL = 60 > ip_total_len
        (5, valid_ip_len + 20, 0, valid_udp_len, 0), // ip_total_len > frame.len()
        (5, u16::MAX, 0, valid_udp_len, 0),          // ip_total_len near u16::MAX
        (5, 27, 0, valid_udp_len, 0),                // ip_total_len < ihl + 8
        (5, valid_ip_len, 0, 7, 0),                  // udp_len < 8
        (5, valid_ip_len, 0, valid_udp_len + 1, 16), // udp_len > ip_end - l4_start
        (5, valid_ip_len, 1, valid_udp_len, 0),      // fragmented IPv4 frame
    ] {
        malformed_cases.push(build_raw_ipv4_udp_frame(
            ihl, ip_len, frag, 53000, udp_len, &query, pad,
        ));
    }

    let cancel = CancellationToken::new();
    let (reply_tx, mut reply_rx) = mpsc::channel(16);
    let mut guest_tx = GuestTx::new(None);
    let mut egress = HostEgress::new(
        GATEWAY_IP,
        GATEWAY_MAC,
        GUEST_IP,
        reply_tx.clone(),
        cancel.clone(),
        1500,
    );
    let mut dhcp = DhcpServer::new(crate::dhcp::DhcpConfig::new(
        GATEWAY_IP,
        Ipv4Addr::new(255, 255, 255, 0),
    ));
    let dns = std::sync::Arc::new(DnsForwarder::new(
        crate::dns::DnsConfig::default().with_upstream(vec![]),
    ));
    let dns_log = crate::darwin::dns_log::DnsResolutionLog::new();

    for bad in malformed_cases {
        assert!(parse_ipv4_udp_datagram(&bad).is_none());
        for kind in [InterceptedKind::Dns, InterceptedKind::Dhcp] {
            let intercepted = InterceptedFrame {
                frame: FrameBuf::from(bad.clone()),
                kind,
            };
            handle_intercepted_frame(
                &intercepted,
                &mut guest_tx,
                &mut egress,
                &mut dhcp,
                &dns,
                &reply_tx,
                &dns_log,
                &cancel,
                GATEWAY_IP,
                GATEWAY_MAC,
                GUEST_MAC,
                1500,
            );
        }
    }
    assert!(!guest_tx.has_backlog());
    assert!(reply_rx.try_recv().is_err());
}

#[tokio::test]
async fn dns_intercept_slices_payload_by_udp_len_stripping_ethernet_padding() {
    use crate::darwin::classifier::{InterceptedFrame, InterceptedKind};
    use crate::datapath::FrameBuf;

    // Short 17-byte DNS query ("x.") whose Ethernet+IPv4+UDP frame is 59 bytes,
    // padded with trailing 0x00 bytes on the wire to >= 60 bytes.
    let query = vec![
        0xCA, 0xFE, // ID
        0x01, 0x00, // RD=1
        0x00, 0x01, // QDCOUNT=1
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // counts
        0x01, b'x', 0x00, // QNAME "x."
        0x00, 0x01, // QTYPE A
        0x00, 0x01, // QCLASS IN
    ];
    let udp_len = (8 + query.len()) as u16;
    let ip_total_len = 20 + udp_len;
    // Include both IP trailing bytes (ip_total_len + 4) and 16 bytes of L2 0x00 padding:
    // strict slicing must cut at `l4_start + udp_len`, stripping both!
    let padded_frame = build_raw_ipv4_udp_frame(5, ip_total_len + 4, 0, 53123, udp_len, &query, 20);
    assert!(padded_frame.len() > 60);
    let parsed = parse_ipv4_udp_datagram(&padded_frame).expect("valid padded frame");
    assert_eq!(parsed.payload, query.as_slice());

    // Strict mock upstream: returns FORMERR if any trailing 0x00 padding leaked.
    let upstream_sock = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let upstream_addr = upstream_sock.local_addr().unwrap();
    let expected_query = query.clone();
    let server = tokio::spawn(async move {
        let mut buf = [0u8; 512];
        let (n, peer) = upstream_sock.recv_from(&mut buf).await.unwrap();
        let received = &buf[..n];
        let reply = if received == expected_query.as_slice() {
            arcbox_dns::build_response_a(received, Ipv4Addr::new(93, 184, 216, 34), 60).unwrap()
        } else {
            // Simulate strict upstream FORMERR on trailing padding bytes.
            let mut formerr = expected_query[..12].to_vec();
            formerr[2] = 0x81;
            formerr[3] = 0x81; // RCODE=1 (FORMERR)
            formerr
        };
        upstream_sock.send_to(&reply, peer).await.unwrap();
        n
    });

    let cancel = CancellationToken::new();
    let (reply_tx, mut reply_rx) = mpsc::channel(16);
    let mut guest_tx = GuestTx::new(None);
    let mut egress = HostEgress::new(
        GATEWAY_IP,
        GATEWAY_MAC,
        GUEST_IP,
        reply_tx.clone(),
        cancel.clone(),
        1500,
    );
    let mut dhcp = DhcpServer::new(crate::dhcp::DhcpConfig::new(
        GATEWAY_IP,
        Ipv4Addr::new(255, 255, 255, 0),
    ));
    let dns = std::sync::Arc::new(DnsForwarder::new(
        crate::dns::DnsConfig::default().with_upstream(vec![upstream_addr]),
    ));
    let dns_log = crate::darwin::dns_log::DnsResolutionLog::new();

    let intercepted = InterceptedFrame {
        frame: FrameBuf::from(padded_frame),
        kind: InterceptedKind::Dns,
    };
    handle_intercepted_frame(
        &intercepted,
        &mut guest_tx,
        &mut egress,
        &mut dhcp,
        &dns,
        &reply_tx,
        &dns_log,
        &cancel,
        GATEWAY_IP,
        GATEWAY_MAC,
        GUEST_MAC,
        1500,
    );

    let received_len = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        received_len,
        query.len(),
        "upstream resolver must receive exact DNS payload without Ethernet padding"
    );

    let reply_frame = tokio::time::timeout(Duration::from_secs(2), reply_rx.recv())
        .await
        .unwrap()
        .expect("expected DNS reply frame");
    let reply_udp = parse_ipv4_udp_datagram(&reply_frame).expect("valid DNS reply UDP frame");
    assert_eq!(
        reply_udp.payload[3] & 0x0F,
        0,
        "upstream reply must be NOERROR, not FORMERR"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn idle_datapath_loop_sleeps_at_zero_hz_and_resumes_on_packet() {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    struct PollCounter<F> {
        inner: Pin<Box<F>>,
        polls: Arc<AtomicUsize>,
    }

    impl<F: Future> Future for PollCounter<F> {
        type Output = F::Output;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            self.inner.as_mut().poll(cx)
        }
    }

    let cancel = CancellationToken::new();
    let (datapath, guest) = fixture(&cancel);
    let polls = Arc::new(AtomicUsize::new(0));
    let running = tokio::spawn(PollCounter {
        inner: Box::pin(datapath.run()),
        polls: Arc::clone(&polls),
    });

    // Let the datapath initialize and park in `tokio::select!`.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    let idle_polls = polls.load(Ordering::SeqCst);
    assert!(idle_polls >= 1);

    // Advance virtual time by 120s in 1s steps: neither fastpath_tick (20ms),
    // timer_wheel_tick (1s), nor maintenance (30s) may wake an idle datapath.
    for _ in 0..120 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(
        polls.load(Ordering::SeqCst),
        idle_polls,
        "idle datapath_loop must run at 0 Hz (zero timer wakeups over 120s)"
    );

    // Injecting an ARP request wakes the datapath immediately and produces a reply.
    let mut arp = vec![0u8; 42];
    arp[0..6].copy_from_slice(&[0xFF; 6]);
    arp[6..12].copy_from_slice(&GUEST_MAC);
    arp[12..14].copy_from_slice(&[0x08, 0x06]);
    arp[14..16].copy_from_slice(&1u16.to_be_bytes());
    arp[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
    arp[18] = 6;
    arp[19] = 4;
    arp[20..22].copy_from_slice(&1u16.to_be_bytes());
    arp[22..28].copy_from_slice(&GUEST_MAC);
    arp[28..32].copy_from_slice(&GUEST_IP.octets());
    arp[38..42].copy_from_slice(&GATEWAY_IP.octets());
    assert_eq!(fd_write(guest.as_raw_fd(), &arp).unwrap(), arp.len());

    let mut reply = [0u8; 128];
    let n = guest.recv(&mut reply).await.unwrap();
    assert!(n >= 42);
    assert_eq!(&reply[12..14], &[0x08, 0x06]);
    assert_eq!(&reply[20..22], &[0x00, 0x02], "expected ARP reply");
    assert!(polls.load(Ordering::SeqCst) > idle_polls);

    // Let the common tail yield and park again, then verify it returns to 0 Hz.
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let settled_polls = polls.load(Ordering::SeqCst);
    for _ in 0..120 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(
        polls.load(Ordering::SeqCst),
        settled_polls,
        "datapath_loop must return to 0 Hz after traffic quiesces"
    );

    cancel.cancel();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn local_and_cached_dns_replies_send_inline_without_spawning() {
    use crate::darwin::classifier::{InterceptedFrame, InterceptedKind};
    use crate::datapath::FrameBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let build_dns_query = |txid: u16, name: &str| {
        let mut q = Vec::with_capacity(64);
        q.extend_from_slice(&txid.to_be_bytes());
        q.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0x00);
        q.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
        let udp_len = (8 + q.len()) as u16;
        let ip_len = 20 + udp_len;
        InterceptedFrame {
            frame: FrameBuf::from(build_raw_ipv4_udp_frame(
                5, ip_len, 0, 53200, udp_len, &q, 0,
            )),
            kind: InterceptedKind::Dns,
        }
    };

    let upstream_sock = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let upstream_addr = upstream_sock.local_addr().unwrap();
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&upstream_hits);
    let _server = tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((n, peer)) = upstream_sock.recv_from(&mut buf).await {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let reply =
                arcbox_dns::build_response_a(&buf[..n], Ipv4Addr::new(93, 184, 216, 34), 60)
                    .unwrap();
            let _ = upstream_sock.send_to(&reply, peer).await;
        }
    });

    let cancel = CancellationToken::new();
    let (reply_tx, mut reply_rx) = mpsc::channel(16);
    let mut guest_tx = GuestTx::new(None);
    let mut egress = HostEgress::new(
        GATEWAY_IP,
        GATEWAY_MAC,
        GUEST_IP,
        reply_tx.clone(),
        cancel.clone(),
        1500,
    );
    let mut dhcp = DhcpServer::new(crate::dhcp::DhcpConfig::new(
        GATEWAY_IP,
        Ipv4Addr::new(255, 255, 255, 0),
    ));
    let dns = Arc::new(DnsForwarder::new(
        crate::dns::DnsConfig::default().with_upstream(vec![upstream_addr]),
    ));
    let claim = arcbox_dns::claims::Claim::generated(
        "myvm.arcbox.local".parse().unwrap(),
        "myvm".into(),
        "test".into(),
    );
    dns.registry()
        .write()
        .unwrap()
        .replace(
            "myvm".into(),
            claim.into(),
            Some(Ipv4Addr::new(10, 0, 2, 55).into()),
        )
        .unwrap();
    let dns_log = crate::darwin::dns_log::DnsResolutionLog::new();

    // 1. Local hit MUST enqueue reply synchronously before returning (no await/yield).
    let mut dispatch = |frame: &InterceptedFrame,
                        log: &crate::darwin::dns_log::DnsResolutionLog| {
        handle_intercepted_frame(
            frame,
            &mut guest_tx,
            &mut egress,
            &mut dhcp,
            &dns,
            &reply_tx,
            log,
            &cancel,
            GATEWAY_IP,
            GATEWAY_MAC,
            GUEST_MAC,
            1500,
        );
    };
    dispatch(&build_dns_query(0x1111, "myvm.arcbox.local"), &dns_log);
    let local_frame = reply_rx
        .try_recv()
        .expect("local DNS reply must be sent inline via try_send without spawning");
    assert_eq!(
        &parse_ipv4_udp_datagram(&local_frame).unwrap().payload[0..2],
        &[0x11, 0x11]
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

    // 2. First external query misses cache, queries upstream async, and populates DnsCache.
    dispatch(&build_dns_query(0x2222, "cached.example.com"), &dns_log);
    let ext_frame1 = tokio::time::timeout(Duration::from_secs(2), reply_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        &parse_ipv4_udp_datagram(&ext_frame1).unwrap().payload[0..2],
        &[0x22, 0x22]
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);

    // 3. Second external query hits DnsCache inline (zero spawn, zero upstream UDP traffic).
    let fresh_log = crate::darwin::dns_log::DnsResolutionLog::new();
    dispatch(&build_dns_query(0x7788, "cached.example.com"), &fresh_log);
    let ext_frame2 = reply_rx
        .try_recv()
        .expect("cached DNS reply must be sent inline via try_send without spawning");
    assert_eq!(
        &parse_ipv4_udp_datagram(&ext_frame2).unwrap().payload[0..2],
        &[0x77, 0x88]
    );
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        1,
        "DnsCache hit must not contact upstream resolver"
    );
    assert_eq!(
        fresh_log.lookup(Ipv4Addr::new(93, 184, 216, 34)).as_deref(),
        Some("cached.example.com")
    );
}

#[tokio::test]
async fn handshake_retransmit_fires_without_waiting_for_one_second_timer_wheel() {
    use arcbox_packet::ethernet::{SynParams, build_tcp_syn_frame};
    use std::time::Instant;

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let _accept = tokio::spawn(async move {
        let _ = listener.accept().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let cancel = CancellationToken::new();
    let (datapath, guest) = fixture(&cancel);
    let running = tokio::spawn(datapath.run());

    let syn = build_tcp_syn_frame(&SynParams {
        src_ip: GUEST_IP,
        dst_ip: GATEWAY_IP,
        src_port: 49200,
        dst_port: port,
        seq: 1000,
        src_mac: GUEST_MAC,
        dst_mac: GATEWAY_MAC,
        mss: 1460,
        wscale: None,
        sack_permitted: false,
    });
    assert_eq!(fd_write(guest.as_raw_fd(), &syn).unwrap(), syn.len());

    let mut buf = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(2), guest.recv(&mut buf))
        .await
        .expect("initial SYN-ACK")
        .unwrap();
    assert_eq!(buf[14 + 20 + 13] & 0x12, 0x12);
    assert!(n >= 54);

    // Do not send the completing ACK: the 200 ms handshake retransmit must
    // fire via the 100 ms retransmit_tick well before the 1 s timer_wheel_tick.
    let started = Instant::now();
    let n2 = tokio::time::timeout(Duration::from_millis(700), guest.recv(&mut buf))
        .await
        .expect("SYN-ACK retransmit must fire well under 1 s")
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(buf[14 + 20 + 13] & 0x12, 0x12);
    assert!(n2 >= 54);
    assert!(
        elapsed >= Duration::from_millis(180) && elapsed < Duration::from_millis(700),
        "expected ~200-300 ms handshake retransmit, got {elapsed:?}"
    );

    cancel.cancel();
    running.await.unwrap().unwrap();
}

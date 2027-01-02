//! Retransmissions of more than one frame's worth of in-flight data must be
//! split exactly like first transmissions, on both the polled and the inline
//! loss-recovery paths.

use super::*;
use std::sync::atomic::Ordering;
use tokio::io::AsyncWriteExt;

/// More than the 64 KiB an IPv4 total-length field can describe.
const IN_FLIGHT: usize = 160 * 1024;
/// Guest window wide enough for `IN_FLIGHT`: 65535 << 2.
const WSCALE: u8 = 2;
const SCALED_WINDOW: u32 = 65535 << WSCALE;

fn large_window_init(our_seq: u32, last_ack: u32, peer_mss: u16) -> FastPathInit {
    FastPathInit {
        our_seq,
        last_ack,
        peer_mss,
        peer_wscale: Some(WSCALE),
        guest_window: SCALED_WINDOW,
    }
}

/// Asserts that `frames` are data frames that each fit the large-frame
/// payload budget and together re-send `[start, start + len)` once, in order.
fn assert_covers_in_bounded_frames(frames: &[Vec<u8>], start: u32, len: usize) {
    assert!(frames.len() > 1, "{len} bytes need more than one frame");
    let mut next = start;
    for frame in frames {
        let ip_len = usize::from(u16::from_be_bytes([
            frame[ETH_HEADER_LEN + 2],
            frame[ETH_HEADER_LEN + 3],
        ]));
        assert_eq!(
            frame.len(),
            ETH_HEADER_LEN + ip_len,
            "IP length matches frame"
        );
        let payload = tcp_payload_len(frame);
        assert!(
            (1..=super::super::LARGE_FRAME_MAX_PAYLOAD).contains(&payload),
            "frame payload {payload} exceeds the large-frame budget"
        );
        assert_eq!(tcp_seq_of(frame), next, "frames are contiguous");
        next = next.wrapping_add(payload as u32);
    }
    assert_eq!(
        next.wrapping_sub(start) as usize,
        len,
        "all in-flight bytes resent"
    );
}

/// Promotes a polled (non-inline) large-frame flow and puts `IN_FLIGHT`
/// download bytes in flight with no guest ACK. The upstream stays open so no
/// FIN joins the retransmission.
async fn polled_flow_in_flight(
    src_port: u16,
    dst_ip: Ipv4Addr,
) -> (TcpBridge, SynFlowKey, tokio::net::TcpStream) {
    let mut bridge = TcpBridge::new(GW_IP);
    bridge.set_fast_path_macs(GW_MAC, GUEST_MAC);
    bridge.enable_large_frames();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, accepted) = tokio::join!(
        tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let (mut server, _) = accepted.unwrap();
    let key = SynFlowKey {
        src_ip: GUEST_IP,
        src_port,
        dst_ip: dst_ip.into(),
        dst_port: 443,
    };
    bridge.promote_to_fast_path(
        key,
        client.unwrap().into_std().unwrap(),
        large_window_init(1, 1, 1460),
    );

    server.write_all(&vec![0x5A; IN_FLIGHT]).await.unwrap();
    let mut sent = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while sent < IN_FLIGHT && std::time::Instant::now() < deadline {
        sent += bridge
            .poll_fast_path()
            .iter()
            .map(|frame| tcp_payload_len(frame))
            .sum::<usize>();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(sent, IN_FLIGHT, "initial transmission");
    (bridge, key, server)
}

#[tokio::test]
async fn polled_rto_retransmit_splits_large_in_flight() {
    let (mut bridge, key, _server) =
        polled_flow_in_flight(40300, Ipv4Addr::new(198, 18, 31, 1)).await;
    backdate_rto_clock(&mut bridge, &key);
    assert_covers_in_bounded_frames(&bridge.poll_fast_path(), 1, IN_FLIGHT);
}

fn assert_newreno_large_frame_recovery(
    bridge: &mut TcpBridge,
    key: &SynFlowKey,
    src_port: u16,
    dst_ip: Ipv4Addr,
    guest_seq: u32,
    base_ack: u32,
) {
    for _ in 0..3 {
        let dup = make_guest_segment(
            (src_port, dst_ip, 443),
            guest_seq,
            base_ack,
            65535,
            0x10,
            &[],
        );
        bridge.try_fast_path_intercept(&dup).expect("intercepted");
    }
    let first = bridge.poll_fast_path();
    assert_eq!(first.len(), 1);
    assert_eq!(tcp_seq_of(&first[0]), base_ack);
    assert_eq!(
        tcp_payload_len(&first[0]),
        super::super::LARGE_FRAME_MAX_PAYLOAD
    );
    assert_eq!(bridge.fast_path_conns[key].rto, super::super::INITIAL_RTO);

    // Further dup-ACKs from the same flight must not re-trigger storms or back off RTO.
    for _ in 0..12 {
        let dup = make_guest_segment(
            (src_port, dst_ip, 443),
            guest_seq,
            base_ack,
            65535,
            0x10,
            &[],
        );
        bridge.try_fast_path_intercept(&dup).expect("intercepted");
    }
    assert!(bridge.poll_fast_path().is_empty());
    assert_eq!(bridge.fast_path_conns[key].rto, super::super::INITIAL_RTO);

    // NewReno partial ACK immediately repairs the next missing chunk.
    let next_seq = base_ack + super::super::LARGE_FRAME_MAX_PAYLOAD as u32;
    let partial = make_guest_segment(
        (src_port, dst_ip, 443),
        guest_seq,
        next_seq,
        65535,
        0x10,
        &[],
    );
    bridge
        .try_fast_path_intercept(&partial)
        .expect("intercepted");
    let second = bridge.poll_fast_path();
    assert_eq!(second.len(), 1);
    assert_eq!(tcp_seq_of(&second[0]), next_seq);
    assert_eq!(
        tcp_payload_len(&second[0]),
        super::super::LARGE_FRAME_MAX_PAYLOAD
    );

    // Full recovery ACK exits fast recovery cleanly.
    let full = make_guest_segment(
        (src_port, dst_ip, 443),
        guest_seq,
        base_ack + IN_FLIGHT as u32,
        65535,
        0x10,
        &[],
    );
    bridge.try_fast_path_intercept(&full).expect("intercepted");
    assert!(bridge.poll_fast_path().is_empty());
    assert!(bridge.fast_path_conns[key].fast_recovery_until.is_none());
}

#[tokio::test]
async fn polled_fast_retransmit_uses_newreno_without_rto_backoff() {
    let dst_ip = Ipv4Addr::new(198, 18, 31, 2);
    let (mut bridge, key, _server) = polled_flow_in_flight(40301, dst_ip).await;
    assert_newreno_large_frame_recovery(&mut bridge, &key, 40301, dst_ip, 1, 1);
}

/// Promotes an inline-owned large-frame flow and has the owner put
/// `IN_FLIGHT` bytes in flight through the shared retransmission ring.
async fn inline_flow_in_flight(
    src_port: u16,
    dst_ip: Ipv4Addr,
) -> (TcpBridge, crate::direct_rx::PromotedConn, SynFlowKey) {
    let sink = std::sync::Arc::new(CaptureSink(std::sync::Mutex::new(None)));
    let mut bridge = TcpBridge::new(GW_IP);
    bridge.set_fast_path_macs(GW_MAC, GUEST_MAC);
    bridge.enable_large_frames();
    bridge.set_conn_sink(std::sync::Arc::clone(&sink) as _);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, accepted) = tokio::join!(
        tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let _server = accepted.unwrap();
    let key = SynFlowKey {
        src_ip: GUEST_IP,
        src_port,
        dst_ip: dst_ip.into(),
        dst_port: 443,
    };
    bridge.promote_to_fast_path(
        key,
        client.unwrap().into_std().unwrap(),
        large_window_init(1000, 2000, 9000),
    );
    let promoted = sink.0.lock().unwrap().take().expect("inline conn");
    owner_sends(&promoted, &vec![0xA5; IN_FLIGHT]);
    assert_eq!(promoted.guest_window.load(Ordering::Relaxed), SCALED_WINDOW);
    (bridge, promoted, key)
}

#[tokio::test]
async fn inline_rto_retransmit_splits_large_in_flight() {
    let (mut bridge, _promoted, key) =
        inline_flow_in_flight(40302, Ipv4Addr::new(198, 18, 31, 3)).await;
    backdate_rto_clock(&mut bridge, &key);
    assert_covers_in_bounded_frames(&bridge.poll_fast_path(), 1000, IN_FLIGHT);
}

#[tokio::test]
async fn inline_fast_retransmit_uses_newreno_without_rto_backoff() {
    let dst_ip = Ipv4Addr::new(198, 18, 31, 4);
    let (mut bridge, _promoted, key) = inline_flow_in_flight(40303, dst_ip).await;
    assert_newreno_large_frame_recovery(&mut bridge, &key, 40303, dst_ip, 2000, 1000);
}

#[tokio::test]
async fn standard_mtu_stale_fast_retransmit_cleared_by_advancing_ack_and_rto_capped() {
    let dst_ip = Ipv4Addr::new(198, 18, 32, 2);
    let mut bridge = TcpBridge::new(GW_IP);
    bridge.set_fast_path_macs(GW_MAC, GUEST_MAC);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, accepted) = tokio::join!(
        tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let (mut server, _) = accepted.unwrap();
    let key = SynFlowKey {
        src_ip: GUEST_IP,
        src_port: 41100,
        dst_ip: dst_ip.into(),
        dst_port: 443,
    };
    bridge.promote_to_fast_path(
        key,
        client.unwrap().into_std().unwrap(),
        large_window_init(1, 1, 1460),
    );

    server.write_all(&vec![0x77; IN_FLIGHT]).await.unwrap();
    let mut sent = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while sent < IN_FLIGHT && std::time::Instant::now() < deadline {
        sent += bridge
            .poll_fast_path()
            .iter()
            .map(|f| tcp_payload_len(f))
            .sum::<usize>();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(sent, IN_FLIGHT);

    for _ in 0..3 {
        let dup = make_guest_segment((41100, dst_ip, 443), 1, 1, 65535, 0x10, &[]);
        bridge.try_fast_path_intercept(&dup).expect("intercepted");
    }
    let healed = make_guest_segment(
        (41100, dst_ip, 443),
        1,
        1 + IN_FLIGHT as u32,
        65535,
        0x10,
        &[],
    );
    bridge
        .try_fast_path_intercept(&healed)
        .expect("intercepted");
    assert!(bridge.poll_fast_path().is_empty());

    server.write_all(&vec![0x88; IN_FLIGHT]).await.unwrap();
    let base = 1 + IN_FLIGHT as u32;
    let mut sent2 = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while sent2 < IN_FLIGHT && std::time::Instant::now() < deadline {
        sent2 += bridge
            .poll_fast_path()
            .iter()
            .map(|f| tcp_payload_len(f))
            .sum::<usize>();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(sent2, IN_FLIGHT);

    backdate_rto_clock(&mut bridge, &key);
    let rto_frames = bridge.poll_fast_path();
    let rto_bytes: usize = rto_frames.iter().map(|f| tcp_payload_len(f)).sum();
    assert_eq!(rto_bytes, super::super::RTO_RETRANSMIT_MAX_BYTES);
    assert_eq!(
        bridge.fast_path_conns[&key].rto,
        super::super::INITIAL_RTO * 2
    );

    let partial = make_guest_segment(
        (41100, dst_ip, 443),
        1,
        base + rto_bytes as u32,
        65535,
        0x10,
        &[],
    );
    bridge
        .try_fast_path_intercept(&partial)
        .expect("intercepted");
    let next_frames = bridge.poll_fast_path();
    assert_eq!(next_frames.len(), 2);
    assert_eq!(tcp_seq_of(&next_frames[0]), base + rto_bytes as u32);
    assert_eq!(tcp_payload_len(&next_frames[0]), 1460);
    assert_eq!(tcp_seq_of(&next_frames[1]), base + rto_bytes as u32 + 1460);
    assert_eq!(tcp_payload_len(&next_frames[1]), 1460);
}

#[tokio::test]
async fn standard_mtu_64_flow_burst_bounds_per_poll_and_inflight_fairly() {
    const FLOWS: usize = 64;
    const BLOB: usize = 256 * 1024;
    let mut bridge = TcpBridge::new(GW_IP);
    bridge.set_fast_path_macs(GW_MAC, GUEST_MAC);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut servers = Vec::with_capacity(FLOWS);
    let mut keys = Vec::with_capacity(FLOWS);

    for i in 0..FLOWS {
        let (client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let (mut server, _) = accepted.unwrap();
        let key = SynFlowKey {
            src_ip: GUEST_IP,
            src_port: 41000 + i as u16,
            dst_ip: Ipv4Addr::new(198, 18, 32, 1).into(),
            dst_port: 443,
        };
        bridge.promote_to_fast_path(
            key,
            client.unwrap().into_std().unwrap(),
            FastPathInit {
                our_seq: 1,
                last_ack: 1,
                peer_mss: 1460,
                peer_wscale: Some(7),
                guest_window: super::super::HONORED_WINDOW_CAP,
            },
        );
        server.write_all(&vec![0x3C; BLOB]).await.unwrap();
        servers.push(server);
        keys.push(key);
    }

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let first_poll = bridge.poll_fast_path();
    let first_bytes: usize = first_poll.iter().map(|f| tcp_payload_len(f)).sum();
    assert!(
        first_bytes <= super::super::POLLED_POLL_BURST_BYTES,
        "single 64-flow poll emitted {first_bytes} bytes (> {})",
        super::super::POLLED_POLL_BURST_BYTES
    );
    assert!(
        first_poll.len() <= 256,
        "single 64-flow poll emitted {} frames (must fit one sendmsg_x batch)",
        first_poll.len()
    );

    for _ in 0..32 {
        let _ = bridge.poll_fast_path();
    }
    let mut total_in_flight = 0u64;
    for key in &keys {
        let conn = &bridge.fast_path_conns[key];
        let in_flight = conn
            .our_seq
            .load(Ordering::Relaxed)
            .wrapping_sub(conn.guest_acked.load(Ordering::Relaxed));
        assert!(
            in_flight <= super::super::MIN_POLLED_WINDOW_CAP,
            "per-flow in-flight {in_flight} exceeded fair-share cap {}",
            super::super::MIN_POLLED_WINDOW_CAP
        );
        assert!(in_flight > 0, "every flow must make forward progress");
        total_in_flight += u64::from(in_flight);
    }
    assert!(
        total_in_flight <= u64::from(super::super::HONORED_WINDOW_CAP),
        "aggregate 64-flow in-flight {total_in_flight} exceeded 2 MiB budget"
    );
    drop(servers);
}

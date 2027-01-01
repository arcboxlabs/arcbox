use super::*;
use crate::direct_rx::TokioFrameConnSink;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn inline_guest_half_close_streams_upstream_response_until_eof_and_reaps() {
    let mut bridge = TcpBridge::new(GW_IP);
    bridge.set_fast_path_macs(GW_MAC, GUEST_MAC);
    let (sink, mut rx) = TokioFrameConnSink::channel(8);
    bridge.set_conn_sink(sink);
    assert!(bridge.is_idle());
    assert!(!bridge.needs_fast_poll());
    assert!(!bridge.has_pending_timers());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client, accepted) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
    let mut server = accepted.unwrap().0;

    let dst_ip = Ipv4Addr::new(198, 18, 30, 200);
    let key = SynFlowKey {
        src_ip: GUEST_IP,
        src_port: 40600,
        dst_ip: dst_ip.into(),
        dst_port: 443,
    };
    bridge.promote_to_fast_path(
        key,
        client.unwrap().into_std().unwrap(),
        fast_path_init(1000, 2000, 9000, Some(7)),
    );
    assert!(!bridge.is_idle());
    assert!(
        !bridge.needs_fast_poll(),
        "quiescent inline flow requires zero 50 Hz polling"
    );
    assert!(
        !bridge.has_pending_timers(),
        "quiescent inline flow with open window requires zero 1 Hz timers"
    );

    // Guest uploads request and half-closes (FIN|ACK).
    let req = b"request-before-fin";
    let fin_req = make_guest_segment((40600, dst_ip, 443), 2000, 1000, 65535, 0x19, req);
    let reply = bridge.try_fast_path_intercept(&fin_req).unwrap();
    assert_eq!(
        tcp_flags_of(&reply),
        0x10,
        "inline guest FIN must emit plain ACK, not premature FIN|ACK"
    );
    assert_eq!(tcp_ack_of(&reply), 2000 + req.len() as u32 + 1);
    assert_eq!(bridge.fast_path_count(), 1);
    assert!(bridge.has_pending_timers());

    // Upstream reads request + clean EOF (Shutdown::Write), then streams response and closes.
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), server.read_to_end(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, req);

    let resp = b"response-after-guest-half-close";
    server.write_all(resp).await.unwrap();
    drop(server);

    let data_frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&data_frame[ETH_HEADER_LEN + 40..], resp);
    let fin_frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(tcp_flags_of(&fin_frame) & 0x01, 0);
    let our_fin_seq = tcp_seq_of(&fin_frame);
    assert_eq!(our_fin_seq, 1000 + resp.len() as u32);

    // Duplicate guest FIN must only re-ACK without double-advancing last_ack.
    let dup_fin = make_guest_segment(
        (40600, dst_ip, 443),
        2000 + req.len() as u32,
        1000,
        65535,
        0x11,
        &[],
    );
    let dup_reply = bridge.try_fast_path_intercept(&dup_fin).unwrap();
    assert_eq!(tcp_flags_of(&dup_reply), 0x10);
    assert_eq!(tcp_ack_of(&dup_reply), 2000 + req.len() as u32 + 1);

    // Guest ACKs upstream data + FIN -> poll_fast_path reaps the inline entry.
    let final_ack = make_guest_segment(
        (40600, dst_ip, 443),
        2000 + req.len() as u32 + 1,
        our_fin_seq + 1,
        65535,
        0x10,
        &[],
    );
    assert!(
        bridge
            .try_fast_path_intercept(&final_ack)
            .unwrap()
            .is_empty()
    );
    assert!(bridge.poll_fast_path().is_empty());
    assert_eq!(bridge.fast_path_count(), 0);
    assert!(bridge.is_idle());
}

#[tokio::test]
async fn inline_zero_window_wakes_on_guest_ack_and_honors_2mib_window_cap() {
    assert_eq!(HONORED_WINDOW_CAP, 2 * 1024 * 1024);

    let mut bridge = TcpBridge::new(GW_IP);
    bridge.set_fast_path_macs(GW_MAC, GUEST_MAC);
    let (sink, mut rx) = TokioFrameConnSink::channel(8);
    bridge.set_conn_sink(sink);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client, accepted) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
    let mut server = accepted.unwrap().0;

    let dst_ip = Ipv4Addr::new(198, 18, 30, 201);
    let key = SynFlowKey {
        src_ip: GUEST_IP,
        src_port: 40601,
        dst_ip: dst_ip.into(),
        dst_port: 443,
    };
    bridge.promote_to_fast_path(
        key,
        client.unwrap().into_std().unwrap(),
        FastPathInit {
            our_seq: 1000,
            last_ack: 2000,
            peer_mss: 1460,
            peer_wscale: Some(7),
            guest_window: 0,
        },
    );
    assert!(
        bridge.has_pending_timers(),
        "zero-window inline flow needs persist timer"
    );

    server.write_all(b"woken-by-guest-ack").await.unwrap();
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err());

    // Guest sends window-opening ACK (window = 32768 << 7 = 4 MiB, capped at 2 MiB budget).
    let win_ack = make_guest_segment((40601, dst_ip, 443), 2000, 1000, 32768, 0x10, &[]);
    bridge.try_fast_path_intercept(&win_ack).unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&frame[ETH_HEADER_LEN + 40..], b"woken-by-guest-ack");
}

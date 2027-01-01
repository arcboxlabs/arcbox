//! Build family-aware download and retransmission frames within the link MTU.

use super::{FastPathConn, GSO_SEGMENT_MSS, LARGE_FRAME_MAX_PAYLOAD, TCP_MIN_MSS};
use crate::ethernet::ETH_HEADER_LEN;
use std::net::IpAddr;

/// Frame-construction context shared by the first-transmission and
/// retransmission paths of `poll_fast_path`.
pub(super) struct FrameCtx {
    pub(super) large_frames: bool,
    pub(super) guest_mss: usize,
    pub(super) gw_mac: [u8; 6],
    pub(super) guest_mac: [u8; 6],
}

/// Returns the payload size of a single emitted download data frame for `conn`.
pub(super) fn segment_payload_len(ctx: &FrameCtx, conn: &FastPathConn) -> usize {
    if ctx.large_frames
        && conn.remote_ip.is_ipv4()
        && conn.guest_ip.is_ipv4()
        && conn.peer_mss >= GSO_SEGMENT_MSS
    {
        return LARGE_FRAME_MAX_PAYLOAD;
    }
    let peer_mss = if conn.guest_ip.is_ipv6() {
        conn.peer_mss.max(1)
    } else {
        conn.peer_mss.max(TCP_MIN_MSS)
    };
    family_mss(conn.guest_ip, ctx.guest_mss).min(usize::from(peer_mss))
}

/// Builds guest-bound TCP data frames for `data` starting at `seq_start`:
/// IPv4 GSO-style frames of at most [`LARGE_FRAME_MAX_PAYLOAD`] bytes when
/// enabled and the peer accepts 1460-byte segments, MSS-clamped segmentation
/// otherwise (each emitted IP packet must fit every link on the path — e.g. a
/// 1500-MTU docker bridge behind a 4000-MTU eth0). Retransmissions pass every
/// in-flight byte (up to the honored window) in one call, so the split here is
/// what keeps each frame within its budget. Does NOT advance `conn.our_seq` —
/// retransmissions re-emit already-consumed sequence space.
pub(super) fn emit_data_frames(
    ctx: &FrameCtx,
    conn: &FastPathConn,
    seq_start: u32,
    data: &[u8],
    frames: &mut Vec<Vec<u8>>,
) {
    if let (IpAddr::V4(remote_ip), IpAddr::V4(guest_ip)) = (conn.remote_ip, conn.guest_ip)
        && ctx.large_frames
        && conn.peer_mss >= GSO_SEGMENT_MSS
    {
        for (index, chunk) in data.chunks(LARGE_FRAME_MAX_PAYLOAD).enumerate() {
            let params = crate::ethernet::TcpFrameParams {
                src_ip: remote_ip,
                dst_ip: guest_ip,
                src_port: conn.remote_port,
                dst_port: conn.guest_port,
                seq: seq_start.wrapping_add((index * LARGE_FRAME_MAX_PAYLOAD) as u32),
                ack: conn.last_ack,
                window: 65535,
                src_mac: ctx.gw_mac,
                dst_mac: ctx.guest_mac,
            };
            frames.push(if ETH_HEADER_LEN + 40 + chunk.len() > 1500 {
                crate::ethernet::build_tcp_data_frame_partial_csum(&params, chunk)
            } else {
                crate::ethernet::build_tcp_data_frame(&params, chunk)
            });
        }
        return;
    }
    let seg = segment_payload_len(ctx, conn);
    let mut offset = 0;
    while offset < data.len() {
        let chunk_end = (offset + seg).min(data.len());
        frames.push(crate::ethernet::build_tcp_data_frame(
            &crate::ethernet::TcpFrameParams {
                src_ip: conn.remote_ip,
                dst_ip: conn.guest_ip,
                src_port: conn.remote_port,
                dst_port: conn.guest_port,
                seq: seq_start.wrapping_add(offset as u32),
                ack: conn.last_ack,
                window: 65535,
                src_mac: ctx.gw_mac,
                dst_mac: ctx.guest_mac,
            },
            &data[offset..chunk_end],
        ));
        offset = chunk_end;
    }
}

pub(super) fn family_mss(ip: IpAddr, ipv4_mss: usize) -> usize {
    if ip.is_ipv6() {
        ipv4_mss.saturating_sub(20).max(1)
    } else {
        ipv4_mss
    }
}

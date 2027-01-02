//! Bridges the net-direct `FrameSink` and `ConnSink` traits (no inject dep)
//! to `arcbox-net-inject`'s waking channels.
//!
//! The VMM layer depends on both `arcbox_net` and `arcbox_net_inject`,
//! so the adapters live here to avoid pulling inject into `arcbox_net`.

/// Bridges `arcbox_net::direct_rx::FrameSink` to `arcbox-net-inject`'s frame
/// channel and wakes a parked `rx-inject` thread on arrival.
pub(super) struct InjectFrameSink {
    pub(super) tx: arcbox_net_inject::wake::WakeSender<Vec<u8>>,
}

impl arcbox_net::direct_rx::FrameSink for InjectFrameSink {
    fn send(&self, frame: Vec<u8>) -> bool {
        self.tx.try_send(frame).is_ok()
    }
}

/// Bridges `arcbox_net::direct_rx::ConnSink` (type-erased, no inject dep)
/// to the `arcbox_net_inject::InlineConn` waking channel.
pub(super) struct InlineConnSinkAdapter {
    pub(super) tx: arcbox_net_inject::wake::WakeSender<arcbox_net_inject::inline_conn::InlineConn>,
}

impl arcbox_net::direct_rx::ConnSink for InlineConnSinkAdapter {
    fn send_conn(&self, conn: arcbox_net::direct_rx::PromotedConn) -> bool {
        // The inject worker cannot retain a managed lease; keep that flow on the bridge.
        let stream = match conn.stream.into_unmanaged() {
            Ok(stream) => stream,
            Err(error) => {
                tracing::debug!(%error, "Inline injection declined managed TCP ownership");
                return false;
            }
        };
        let inline = arcbox_net_inject::inline_conn::InlineConn {
            stream,
            remote_ip: conn.remote_ip,
            guest_ip: conn.guest_ip,
            remote_port: conn.remote_port,
            guest_port: conn.guest_port,
            our_seq: conn.our_seq,
            last_ack: conn.last_ack,
            guest_acked: conn.guest_acked,
            guest_window: conn.guest_window,
            gw_mac: conn.gw_mac,
            guest_mac: conn.guest_mac,
            host_eof: false,
            dead: conn.dead,
            retx: conn.retx,
        };
        self.tx.try_send(inline).is_ok()
    }
}

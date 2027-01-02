//! Async event loop bridging the guest VM network FD to the host network stack.
//!
//! # Datapath
//!
//! ```text
//! Guest VM
//!     ↕ VirtIO (VZ framework)
//! VZFileHandleNetworkDeviceAttachment
//!     ↕ socketpair FD (L2 Ethernet frames)
//! FrameClassifier (demultiplexes by protocol)
//!     ├─ ARP            → ArpResponder
//!     ├─ TCP SYN        → TcpBridge::handle_outbound_syn
//!     ├─ TCP (live)     → TcpBridge fast path / handshake-complete
//!     ├─ UDP:67 (DHCP)  → DhcpServer → reply to guest
//!     ├─ UDP:53 to gw   → DnsForwarder → reply to guest
//!     ├─ UDP (other)    → UdpProxy → reply to guest
//!     └─ ICMP           → IcmpProxy → reply to guest
//! ```
//!
//! There is no userspace TCP state machine. All TCP handshake work is done
//! by the in-shim `TcpBridge`; data frames flow via the fast path or the
//! zero-copy inline inject thread.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use splicetcp::{FdFrameSource, FrameSource};

use crate::darwin::classifier::FrameClassifier;
use crate::darwin::egress::HostEgress;
use crate::darwin::inbound_relay::InboundCommand;
use crate::darwin::proxy_detect::ProxyEnvironment;
use crate::darwin::tcp_bridge::TcpBridge;
use crate::dhcp::DhcpServer;
use crate::dns::DnsForwarder;

mod control;
mod fd;
mod guest_tx;
mod intercept;
#[cfg(test)]
mod tests;

pub use control::DatapathControl;
use fd::{FdWrapper, set_nonblocking};
use guest_tx::{DeliveryClass, GuestTx, NOBUFS_RETRY_DELAY, drain_cmd_rx, drain_reply_rx};
use intercept::{handle_intercepted_frame, process_inbound_cmd};

/// Async network datapath bridging guest ↔ host via `FrameClassifier`
/// demultiplexing and socket proxying.
///
/// `FrameClassifier` routes ARP (inline reply) and TCP (ordered handshake
/// and fast-path drain). DHCP, DNS, UDP, and ICMP are intercepted and handled
/// by the corresponding proxy modules.
pub struct NetworkDatapath {
    /// Host end of the socketpair (guest L2 Ethernet frames).
    pub guest_fd: OwnedFd,
    /// Socket proxy for ICMP/UDP/TCP traffic.
    pub egress: HostEgress,
    /// Channel receiving L2 reply frames from the socket proxy.
    pub reply_rx: mpsc::Receiver<Vec<u8>>,
    /// Channel receiving inbound commands from `InboundListenerManager`.
    pub cmd_rx: mpsc::Receiver<InboundCommand>,
    /// DHCP server.
    pub dhcp_server: DhcpServer,
    /// DNS forwarder.
    pub dns_forwarder: DnsForwarder,
    /// DNS resolution log: maps IPs back to domain names for proxy-aware TCP.
    pub dns_log: super::dns_log::DnsResolutionLog,
    /// Gateway MAC address used in L2 headers sent to the guest.
    pub gateway_mac: [u8; 6],
    /// Gateway IP address.
    pub gateway_ip: Ipv4Addr,
    /// Guest IP address (for inbound TCP connections).
    pub guest_ip: Ipv4Addr,
    /// Cancellation token for graceful shutdown.
    pub cancel: CancellationToken,
    /// Guest link MTU. Guest-bound UDP datagrams above it are IPv4-fragmented
    /// so no injected frame exceeds what the NIC delivers (ABX-428).
    pub mtu: usize,
    /// Frame sink for host-to-guest RX injection. When set, all frames
    /// destined for the guest go through this sink (to the inject thread)
    /// instead of the socketpair write_queue.
    pub frame_sink: Option<std::sync::Arc<dyn crate::direct_rx::FrameSink>>,
    /// Connection sink for promoted fast-path TCP connections. When set,
    /// `TcpBridge` can send promoted connections to the RX inject thread
    /// for inline (zero-copy) host→guest data transfer.
    pub conn_sink: Option<std::sync::Arc<dyn crate::direct_rx::ConnSink>>,
    /// Proxy the guest's TCP and UDP egress is tunnelled through, already
    /// resolved from the operator's policy. `None` connects everything
    /// directly.
    pub proxy_env: Option<ProxyEnvironment>,
    /// Outbound egress policy enforced across TCP, UDP, ICMP, and gateway DNS.
    pub egress_policy: arcbox_proxy::EgressPolicy,
    /// When `true`, uses the compact Sandbox packet pool preset on [`FrameClassifier`].
    pub compact_pool: bool,
    /// Requests from [`DatapathControl`] handles (see [`Self::control`]).
    control_rx: mpsc::UnboundedReceiver<control::Command>,
    control_tx: mpsc::UnboundedSender<control::Command>,
}

impl NetworkDatapath {
    /// Creates a new datapath.
    ///
    /// `guest_fd` is the host side of the socketpair passed to VZ.
    /// `egress` and `reply_rx` are created via `HostEgress::new()`.
    /// Egress connects directly until [`Self::set_proxy_env`] installs a
    /// proxy.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        guest_fd: OwnedFd,
        egress: HostEgress,
        reply_rx: mpsc::Receiver<Vec<u8>>,
        cmd_rx: mpsc::Receiver<InboundCommand>,
        dhcp_server: DhcpServer,
        dns_forwarder: DnsForwarder,
        gateway_ip: Ipv4Addr,
        guest_ip: Ipv4Addr,
        gateway_mac: [u8; 6],
        cancel: CancellationToken,
        mtu: usize,
    ) -> Self {
        let egress_policy = egress.egress_policy().clone();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        Self {
            guest_fd,
            egress,
            reply_rx,
            cmd_rx,
            dhcp_server,
            dns_forwarder,
            dns_log: super::dns_log::DnsResolutionLog::new(),
            gateway_mac,
            gateway_ip,
            guest_ip,
            cancel,
            mtu,
            frame_sink: None,
            conn_sink: None,
            proxy_env: None,
            egress_policy,
            compact_pool: false,
            control_rx,
            control_tx,
        }
    }

    /// A handle for requests to this datapath once it runs.
    #[must_use]
    pub fn control(&self) -> DatapathControl {
        DatapathControl {
            tx: self.control_tx.clone(),
        }
    }

    /// Tunnels guest egress through `env`'s proxy, honouring its bypass list.
    pub fn set_proxy_env(&mut self, env: ProxyEnvironment) {
        self.proxy_env = Some(env);
    }

    /// Configures the outbound [`EgressPolicy`](arcbox_proxy::EgressPolicy) on
    /// both [`HostEgress`] and the [`TcpBridge`] created by [`Self::run`].
    pub fn set_egress_policy(&mut self, policy: arcbox_proxy::EgressPolicy) {
        self.egress.set_egress_policy(policy.clone());
        self.egress_policy = policy;
    }

    /// Selects the compact Sandbox packet pool (`256` × `2 KiB` + `32` × `64 KiB`)
    /// when `compact` is `true`.
    pub fn set_compact_pool(&mut self, compact: bool) {
        self.compact_pool = compact;
    }

    /// Attaches a frame sink for host-to-guest RX injection.
    ///
    /// When set, frames are delivered through the sink (typically a crossbeam
    /// channel to the RX inject thread) instead of the socketpair write path.
    pub fn set_frame_sink(&mut self, sink: std::sync::Arc<dyn crate::direct_rx::FrameSink>) {
        self.frame_sink = Some(sink);
    }

    /// Attaches a connection sink for promoted fast-path TCP connections.
    ///
    /// When set, `TcpBridge` can send promoted connections to the RX inject
    /// thread for inline (zero-copy) host-to-guest data transfer.
    pub fn set_conn_sink(&mut self, sink: std::sync::Arc<dyn crate::direct_rx::ConnSink>) {
        self.conn_sink = Some(sink);
    }

    /// Runs the event loop until the cancellation token fires.
    ///
    /// Consumes `self` and destructures to avoid borrow conflicts between
    /// the AsyncFd wrappers and the mutable network processing state.
    ///
    /// # Errors
    ///
    /// Returns an error if the AsyncFd registration fails.
    pub async fn run(self) -> io::Result<()> {
        let Self {
            guest_fd,
            mut egress,
            mut reply_rx,
            mut cmd_rx,
            mut dhcp_server,
            dns_forwarder,
            dns_log,
            gateway_mac,
            gateway_ip,
            guest_ip,
            cancel,
            mtu,
            frame_sink,
            conn_sink,
            proxy_env,
            egress_policy,
            compact_pool,
            mut control_rx,
            control_tx,
        } = self;
        let dns_forwarder = std::sync::Arc::new(dns_forwarder);
        // Only external handles keep the control channel open.
        drop(control_tx);
        let mut control_open = true;

        // Set guest_fd to non-blocking for AsyncFd.
        let guest_raw_fd = guest_fd.as_raw_fd();
        set_nonblocking(guest_raw_fd)?;

        // Ingest seam: an FdFrameSource over the (now non-blocking) socketpair
        // feeds raw frames to the classifier. The same fd is owned by the
        // AsyncFd below for readiness; FdFrameSource holds it non-owning.
        let mut source = FdFrameSource::new(guest_raw_fd);

        // Frame classifier — fed frames via the source; it owns no fd.
        let mut device = if compact_pool {
            FrameClassifier::compact(gateway_ip, mtu)
        } else {
            FrameClassifier::new(gateway_ip, mtu)
        };
        device.set_gateway_mac(gateway_mac);

        // TCP shim: handshake synthesizer + fast-path data plane.
        let mut tcp_bridge = TcpBridge::new(gateway_ip);
        egress.set_egress_policy(egress_policy.clone());
        tcp_bridge.set_egress_policy(egress_policy);

        // Enable large frame mode when using the channel-based FrameSink
        // (no socketpair 2048-byte datagram limit). This sends entire
        // read buffers (up to 32KB) as single frames, reducing per-frame
        // overhead by 10-30x.
        if frame_sink.is_some() {
            tcp_bridge.enable_large_frames();
        }

        // Attach connection sink so promoted fast-path connections can be
        // forwarded to the RX inject thread for inline transfer.
        if let Some(ref sink) = conn_sink {
            tcp_bridge.set_conn_sink(sink.clone());
        }

        // Proxy-aware egress, per the operator's policy. TCP and UDP get the
        // same environment so both reverse fake-IPs and honour the proxy and
        // its bypass list (HTTP proxies cannot carry UDP, so only a SOCKS
        // proxy actually routes UDP). Without a proxy the bridge still gets
        // the DNS log, so flow metadata keeps recovering domains.
        match proxy_env {
            Some(env) => {
                egress.set_proxy_awareness(dns_log.clone(), env.clone());
                tcp_bridge.set_proxy_awareness(dns_log.clone(), env);
            }
            None => tcp_bridge.set_dns_log(dns_log.clone()),
        }

        // SAFETY: FdWrapper owns guest_fd until deregistration; the datapath never replaces or closes it.
        let guest_async = unsafe { AsyncFd::register(FdWrapper(guest_fd)) }?;

        // Clone the reply sender for async DNS forwarding tasks.
        let dns_reply_tx = egress.reply_sender();

        let mut guest_mac: Option<[u8; 6]> = None;

        // Guest→host frame counter (diagnostics; see GuestTx::log_stats).
        let mut rx_frames: u64 = 0;

        // Guest-bound frame sink: owns the pending queue and the lossless
        // backpressure state machine (see the guest_tx module docs).
        let mut guest_tx = GuestTx::new(frame_sink);

        // Retry driver for an ENOBUFS-blocked backlog. A persistent interval
        // (rather than a per-iteration `sleep`) survives other select! arms
        // firing more often than the retry period — a fresh sleep would be
        // reset every iteration and never complete under load.
        let mut nobufs_retry = tokio::time::interval(NOBUFS_RETRY_DELAY);
        nobufs_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Unified timer wheel for flow timeout management (1s tick).
        // Replaces per-flow tokio::time::timeout() objects with a single
        // shared timer, reducing wakeup count from O(active_flows) to O(1).
        let mut timer_wheel =
            crate::timer_wheel::TimerWheel::<std::net::SocketAddr>::new(Duration::from_secs(1));
        let mut timer_wheel_tick = tokio::time::interval(Duration::from_secs(1));
        timer_wheel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Periodic maintenance interval for cleaning up stale flows.
        let mut maintenance = tokio::time::interval(Duration::from_secs(30));
        maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Wakes the loop when a pending handshake's host connect resolves,
        // so the SYN-ACK goes out immediately (an idle loop otherwise sits
        // in select! until the next guest frame or the 1 s tick — that tick
        // dominated fresh-connection latency at ~2 s per sequential fetch).
        let handshake_waker = std::sync::Arc::new(tokio::sync::Notify::new());
        tcp_bridge.set_handshake_waker(handshake_waker.clone());

        // Fast poll cadence while fast-path connections exist: their host
        // sockets have no readiness registration (they are polled), so
        // without this an idle connection's first response bytes wait for
        // the next guest frame or the 1 s tick. 20 ms bounds first-byte
        // latency at negligible idle cost (50 polls/s only while flows
        // are open); sustained transfers self-sustain via guest ACK frames.
        let mut fastpath_tick = tokio::time::interval(Duration::from_millis(20));
        fastpath_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Retransmit cadence for 200 ms-class TCP timers (handshake retries,
        // download RTO, zero-window persist) when `fastpath_tick` is inactive
        // (e.g. inline-owned flows, host-EOF tails, or idle-loop handshakes),
        // so 200 ms timers are not quantized to the 1 s `timer_wheel_tick`.
        // Gated to 0 Hz when idle or when all flows are quiescent.
        let mut retransmit_tick = tokio::time::interval(Duration::from_millis(100));
        retransmit_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut prev_retry = false;
        let mut prev_fast_poll = false;
        let mut prev_retransmit_tick = false;
        let mut prev_timer_tick = false;
        let mut prev_maintenance = false;

        tracing::info!("Network datapath started (TCP shim + socket proxy mode)");

        loop {
            let awaits_writable = guest_tx.awaits_writable();
            let awaits_retry = guest_tx.awaits_retry();
            let needs_fast_poll = tcp_bridge.needs_fast_poll();
            let needs_retransmit_tick = !needs_fast_poll && tcp_bridge.has_retransmit_timers();
            let needs_timer_tick = !timer_wheel.is_empty() || tcp_bridge.has_pending_timers();
            let needs_maintenance =
                egress.has_active_flows() || !tcp_bridge.is_idle() || guest_tx.has_backlog();

            if awaits_retry && !prev_retry {
                nobufs_retry.reset();
            }
            if needs_fast_poll && !prev_fast_poll {
                fastpath_tick.reset();
            }
            if needs_retransmit_tick && !prev_retransmit_tick {
                retransmit_tick.reset();
            }
            if needs_timer_tick && !prev_timer_tick {
                timer_wheel_tick.reset();
            }
            if needs_maintenance && !prev_maintenance {
                maintenance.reset();
            }
            prev_retry = awaits_retry;
            prev_fast_poll = needs_fast_poll;
            prev_retransmit_tick = needs_retransmit_tick;
            prev_timer_tick = needs_timer_tick;
            prev_maintenance = needs_maintenance;

            tokio::select! {
                biased;

                () = cancel.cancelled() => {
                    tracing::info!("Network datapath shutting down");
                    break;
                }

                command = control_rx.recv(), if control_open => match command {
                    Some(control::Command::AbortTcp(reply)) => {
                        let mut resets = Vec::new();
                        tcp_bridge.abort(|frame| resets.push(frame));
                        let _ = reply.send(resets);
                    }
                    Some(control::Command::SendToGuest(frames)) => {
                        for frame in frames {
                            guest_tx.send(frame, DeliveryClass::Reliable);
                        }
                        guest_tx.flush(guest_raw_fd);
                    }
                    None => control_open = false,
                },

                // Drain an EAGAIN-blocked backlog when the guest FD becomes
                // writable. An ENOBUFS-blocked backlog is timer-driven below:
                // write-readiness is not a reliable signal for a full peer
                // receive buffer on a macOS AF_UNIX datagram socket.
                writable = guest_async.writable(), if awaits_writable => {
                    let mut guard = writable?;
                    guest_tx.flush(guest_raw_fd);
                    if guest_tx.awaits_writable() {
                        // Still blocked: clear readiness so the next poll
                        // waits for a fresh writability edge.
                        guard.clear_ready();
                    }
                }

                // Timer-driven drain for any pending backlog. This is the
                // sole resume path for ENOBUFS and the safety net for
                // EAGAIN, where a missed writability edge would otherwise
                // wedge all guest-bound traffic permanently.
                _ = nobufs_retry.tick(), if awaits_retry => {
                    guest_tx.flush(guest_raw_fd);
                }

                // Guest → Host: read frames, classify, and dispatch.
                readable = guest_async.readable() => {
                    let mut guard = readable?;
                    let prev_mac = guest_mac;
                    // Drain all available frames from the source, classifying each.
                    // This is the FdFrameSource + classify_frame composition that
                    // replaced the classifier's old fd-owning drain_guest_fd.
                    source.drain(|frame| {
                        rx_frames += 1;
                        device.classify_frame(frame, &mut guest_mac);
                    });
                    // We drained until WouldBlock; clear readiness to avoid
                    // spinning on the biased readable arm.
                    guard.clear_ready();

                    // Record guest MAC the first time we see it so outbound
                    // shim-built frames carry the correct Ethernet destination.
                    if prev_mac.is_none()
                        && let Some(gmac) = guest_mac
                    {
                        tcp_bridge.set_fast_path_macs(gateway_mac, gmac);
                    }

                    // Promote handshake ACKs before processing later data in the same source drain.
                    for reply in device.drain_tcp(&mut tcp_bridge) {
                        guest_tx.send(reply, DeliveryClass::Reliable);
                    }

                    // Flush ARP replies produced inline by the classifier.
                    for reply in device.take_arp_replies() {
                        guest_tx.send(reply, DeliveryClass::Lossy);
                    }

                    // Process intercepted frames (DHCP, DNS, UDP, ICMP).
                    let intercepted = device.take_intercepted();
                    for intercepted_frame in &intercepted {
                        handle_intercepted_frame(
                            intercepted_frame,
                            &mut guest_tx,
                            &mut egress,
                            &mut dhcp_server,
                            &dns_forwarder,
                            &dns_reply_tx,
                            &dns_log,
                            &cancel,
                            gateway_ip,
                            gateway_mac,
                            guest_mac.unwrap_or([0xFF; 6]),
                            mtu,
                        );
                    }

                    // New outbound SYNs: route to the hand-rolled handshake
                    // synthesizer. The shim owns this path end-to-end and
                    // emits the SYN-ACK via poll_handshakes once the async
                    // host connect resolves.
                    let gated_syns = device.take_gated_syns();
                    let gmac = guest_mac.unwrap_or([0xFF; 6]);
                    for syn in &gated_syns {
                        if let Some(rst) = tcp_bridge.handle_outbound_syn(&syn.frame, gateway_mac, gmac) {
                            guest_tx.send(rst, DeliveryClass::Reliable);
                        }
                    }

                }

                // Proxy → Guest: relay reply frames from socket proxy.
                // Always poll — the bounded channel (256) provides natural backpressure
                // to spawned tasks. Gating on backlog depth starved DNS replies.
                Some(reply_frame) = reply_rx.recv() => {
                    guest_tx.send(reply_frame, DeliveryClass::Lossy);
                }

                // Inbound commands from InboundListenerManager.
                Some(cmd) = cmd_rx.recv() => {
                    process_inbound_cmd(
                        cmd,
                        &mut tcp_bridge,
                        &mut egress,
                        guest_ip,
                        gateway_ip,
                        guest_mac,
                    );
                }

                // Periodic maintenance — gated to 0 Hz when no timers or flows are active.
                _ = timer_wheel_tick.tick(), if needs_timer_tick => {
                    // Advance the timer wheel and handle expired flow timers.
                    // TODO: Migrate tcp_bridge SYN gate and egress UDP/ICMP
                    // per-flow timeouts to use timer_wheel.register() instead of
                    // spawning independent tokio::time::timeout() tasks. For now
                    // the wheel is wired but consumers are not yet migrated.
                    let expired = timer_wheel.advance();
                    for entry in &expired {
                        tracing::trace!(
                            "Timer wheel expired: {:?} action={:?}",
                            entry.key,
                            entry.action
                        );
                    }
                    // Feed expired entries back to egress for cleanup
                    for entry in expired {
                        use crate::timer_wheel::TimerAction;
                        match entry.action {
                            TimerAction::UdpFlowExpiry | TimerAction::IcmpTimeout => {
                                egress.expire_flow(entry.key);
                            }
                            _ => {}
                        }
                    }
                }

                _ = maintenance.tick(), if needs_maintenance => {
                    egress.maintenance();
                    guest_tx.log_stats(rx_frames);
                }

                // A pending handshake's host connect resolved — fall through
                // so poll_handshakes() in the common tail emits the SYN-ACK
                // right away.
                () = handshake_waker.notified() => {}

                // Bounded 200 ms-class retry latency when fastpath_tick is off
                // (inline flows, host-EOF tails, or idle-loop handshakes).
                _ = retransmit_tick.tick(), if needs_retransmit_tick => {}

                // Bounded first-byte latency for polled fast-path sockets;
                // gated on active pollable work so quiescent/inline flows run at 0 Hz.
                _ = fastpath_tick.tick(), if needs_fast_poll => {}
            }

            // ── Common tail: run on every iteration regardless of which
            //    branch fired. This ensures handshake retransmissions,
            //    tcp_bridge relay, and frame flushing are never starved.

            // 1. Drive the hand-rolled handshake synthesizer. Emits SYN-ACKs
            //    when host connects complete (PassiveOpen), SYNs for
            //    active-open (ActiveOpen), and retransmits under loss.
            let hs_frames = tcp_bridge.poll_handshakes();
            for frame in hs_frames {
                guest_tx.send(frame, DeliveryClass::Reliable);
            }

            // 1.5. Drain inbound listener commands so `cmd_rx.recv()` cannot be
            //      starved by the biased readable branch under sustained traffic.
            drain_cmd_rx(
                &mut cmd_rx,
                &mut tcp_bridge,
                &mut egress,
                guest_ip,
                gateway_ip,
                guest_mac,
            );

            // 2. Flush everything queued so far (this iteration's ACKs,
            //    handshake frames and intercept replies) in one batched
            //    write. This must precede the gate below: `has_backlog` only
            //    means backpressure once the frames have been offered to the
            //    guest FD — before a flush it is merely "produced this
            //    iteration", which would gate the poll on every pass.
            guest_tx.flush(guest_raw_fd);

            // 3. Poll fast-path host streams for inbound data and inject
            //    constructed frames directly to guest — but only when no
            //    backlog is pending. Skipping the poll leaves host-socket
            //    data in the host kernel's receive buffer, closing the
            //    host-side TCP window so the remote sender throttles instead
            //    of the datapath dropping frames (lossless backpressure —
            //    preferable even though the bridge can retransmit, since
            //    retransmission costs a round trip per loss).
            if guest_tx.has_backlog() {
                guest_tx.stats.gated_polls += 1;
            } else {
                for frame in tcp_bridge.poll_fast_path() {
                    guest_tx.send(frame, DeliveryClass::Reliable);
                }
            }

            // 4. Second flush: the fast-path frames and proxy replies queued
            //    since the flush above. Frames therefore never wait for a
            //    later loop iteration to reach the guest.
            drain_reply_rx(&mut reply_rx, &mut guest_tx);
            guest_tx.flush(guest_raw_fd);

            // Yield to the tokio runtime so spawned tasks (e.g. host relay
            // read/write) get a chance to run on this worker thread. Without
            // this, the tight synchronous common-tail loop can starve spawned
            // tasks for seconds.
            tokio::task::yield_now().await;
        }

        Ok(())
    }
}
